// wire_streams.rs — the version 1 event and redacted-log streams, driven end to
// end over real unix sockets by the real client (feature
// `fastenv-wire-event-log-streams`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("The wire event and log streams, as
//     implemented")
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md
//
// What is real here. The daemon is a separate operating-system process. Each
// stream is a real unix socket connection with SO_PASSCRED on, opened by one
// request line that presents a signed job token and is bound to the kernel's
// view of the process that wrote it. The workload is a real `/bin/sh` that
// prints to a real pipe; its output is captured into the bounded spool as
// `0600` files under a `0700` directory, redacted, and published to the public
// stream. The journal, the admission ledger and the spool are fsynced to disk.
// The daemon is ended with SIGKILL, and the next daemon reconciles from the
// journal and the spool before it answers anything.
//
// What is a fixture. cgroup v2 delegation (`wire_server::fixture`, as in
// wire_lifecycle.rs), the launcher (a forked child that holds at the same
// barrier code fastenv-ns runs and whose stdout and stderr are the capture
// pipe), and the leak detector's fingerprint set, which CCSD owns in the real
// system. The run therefore proves the streams, their scoping, their bounds,
// their durability and their refusals; it proves no containment and no
// profile, and it is advisory developer-host evidence, never grant-tier proof.
//
// Defeat runs, at the end of this file:
//   - `defeat_run_without_the_mid_flight_recheck_a_revoked_token_keeps_reading`
//     drops the per-batch authority check. A token revoked while a stream is
//     open goes on being served bytes the workload printed after the
//     revocation; undefeated the stream ends as `grant-revoked` and those
//     bytes never reach it.
//   - `defeat_run_without_the_scope_narrowing_a_stream_shows_another_principal`
//     drops the scope and principal narrowing of the event feed. Another
//     principal's incarnation events reach this caller's stream; undefeated it
//     sees only its own scope's.
//   - `defeat_run_with_one_shared_offset_space_replays_the_wrong_bytes` lets
//     one cursor address either stream. A raw position presented to the public
//     log stream is then answered with the public bytes at that number;
//     undefeated it is refused by name as `unknown-public-segment`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Credentials, Cursor, DeploymentId, Envelope, Event, Generation,
    ImageRef, IncarnationId, Limits, LogChunk, LogCursor, Mutation, NetworkSpec, Next, Operation,
    OperationState, RequestId, Scope, ServiceId, ServiceSpec, SessionId, StreamEnd, StreamItem,
    StreamRequest, UnixStreamDialer, UnixTransport, WireBackend,
};
use fastenv::launcher::barrier::host_boot_id;
use fastenv::launcher::barrier::{read_line, Held, HoldLauncher};
use fastenv::log_pipeline::detect::{Fingerprints, Redactor};
use fastenv::log_pipeline::{Monitoring, Settings};
use fastenv::ns;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture, LogCapture};
use serde_json::{json, Value};

const CALLER: &str = "caller";
const STRANGER: &str = "stranger";
const JOB: &str = "job-wire-streams";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "render";
const OTHER_SERVICE: &str = "other";

/// The planted credential. The workload prints it in the clear; no byte of it
/// may reach the public stream, and every byte of it must still be in the
/// protected spool for the monitor CCSD owns.
const SECRET: &str = "sk-live-wire-stream-7f3a9c2e5b8d41";
const LEASE: &str = "lease-wire-stream";
const KEY: [u8; 32] = [19u8; 32];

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

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The grant the operator issues to one enrolled caller: the lifecycle it
/// drives, the two reads that open a stream, and nothing else. `events` and
/// `logs` are named here, so a stream a grant does not name is refused by the
/// gate before this feature is reached at all.
fn grant(service: &str) -> Grant {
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
            "logs",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[service]),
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

/// A workload that prints `lines` lines, four of them carrying the planted
/// credential in a different shape, and then sleeps. Everything it prints goes
/// down the capture pipe the launcher gave it as stdout and stderr.
fn spec(lines: usize, per_line_ms: u64) -> ServiceSpec {
    let b64 = base64_of(SECRET.as_bytes());
    let hex = SECRET.as_bytes().iter().fold(String::new(), |mut s, b| {
        s.push_str(&format!("{b:02x}"));
        s
    });
    let (head, tail) = SECRET.split_at(12);
    let sleep = if per_line_ms == 0 {
        String::new()
    } else {
        format!("sleep {}.{:03}; ", per_line_ms / 1000, per_line_ms % 1000)
    };
    let command = format!(
        "echo 'plain {SECRET}'; echo 'base64 {b64}'; echo 'hex {hex}'; \
         printf 'split %s' '{head}'; echo '{tail}'; \
         i=1; while [ $i -le {lines} ]; do echo \"line-$i padding-padding-padding\"; \
         {sleep}i=$((i+1)); done; exec sleep 300"
    );
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec!["/bin/sh".into(), "-c".into(), command],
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
        image_user: None,
    }
}

fn base64_of(b: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | (*c.get(2).unwrap_or(&0) as u32);
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn envelope(
    session: &SessionId,
    request: u64,
    generation: Option<u64>,
    incarnation: Option<&IncarnationId>,
    service: &str,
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

// ---- the capture-pipe launcher ----------------------------------------------

/// A fixture launcher with no isolation: a forked child that holds at the same
/// barrier code fastenv-ns runs (`ns::hold_at_barrier`) and then execs, with
/// its stdout and stderr replaced by the capture pipe it hands the daemon. It
/// proves the barrier protocol and the capture path on any host, and makes no
/// isolation claim.
struct CapturingHold {
    dir: PathBuf,
}

impl HoldLauncher for CapturingHold {
    fn name(&self) -> String {
        "capturing-hold".into()
    }

    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        let p = self.dir.join(format!("sentinel-{tag}"));
        (p.display().to_string(), p)
    }

    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> std::io::Result<Held> {
        let args: Vec<CString> = argv
            .iter()
            .map(|a| CString::new(a.as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let mut status_fds = [0i32; 2];
        let mut out_fds = [0i32; 2];
        // SAFETY: each is a valid two-int buffer.
        unsafe {
            if libc::pipe2(status_fds.as_mut_ptr(), libc::O_CLOEXEC) < 0
                || libc::pipe2(out_fds.as_mut_ptr(), libc::O_CLOEXEC) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        // SAFETY: pipe2 returned four new descriptors that nobody else owns.
        let (mut status_r, status_w, out_r, out_w) = unsafe {
            (
                File::from_raw_fd(status_fds[0]),
                OwnedFd::from_raw_fd(status_fds[1]),
                File::from_raw_fd(out_fds[0]),
                OwnedFd::from_raw_fd(out_fds[1]),
            )
        };
        let (b, s, o) = (barrier.as_raw_fd(), status_w.as_raw_fd(), out_w.as_raw_fd());
        // SAFETY: the child makes only async-signal-safe calls on memory
        // prepared above, then execs or exits.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pid == 0 {
            unsafe {
                let hb = libc::fcntl(b, libc::F_DUPFD, 10);
                let hs = libc::fcntl(s, libc::F_DUPFD, 10);
                let ho = libc::fcntl(o, libc::F_DUPFD, 10);
                if hb < 0
                    || hs < 0
                    || ho < 0
                    // The job's output goes to the capture pipe and nowhere
                    // else: the daemon is its only reader.
                    || libc::dup2(ho, 1) < 0
                    || libc::dup2(ho, 2) < 0
                    || libc::dup2(hs, ns::STATUS_FD) < 0
                    || libc::dup2(hb, ns::BARRIER_FD) < 0
                {
                    libc::_exit(ns::SETUP_FAILED);
                }
                libc::close_range(ns::BARRIER_FD as u32 + 1, u32::MAX, 0);
                if let Err((step, _)) = ns::hold_at_barrier(ns::STATUS_FD) {
                    let _ = step;
                    libc::_exit(ns::SETUP_FAILED);
                }
                libc::fcntl(ns::STATUS_FD, libc::F_SETFD, libc::FD_CLOEXEC);
                libc::execvp(ptrs[0], ptrs.as_ptr());
                libc::_exit(127);
            }
        }
        drop(status_w);
        drop(out_w);
        drop(barrier);
        match read_line(&mut status_r, Duration::from_secs(10)) {
            Ok(Some(l)) if l == ns::PREPARED_LINE => {}
            other => {
                // SAFETY: the child this call forked.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                ns::wait_for(pid);
                return Err(std::io::Error::other(format!(
                    "the job did not say prepared: {other:?}"
                )));
            }
        }
        Ok(Held {
            pid: pid as u32,
            status: status_r,
            wait: Box::new(move || ns::exit_code(ns::wait_for(pid))),
            output: Some(out_r),
            // This fixture installs no relay descriptor and starts no agent.
            relay_agent: None,
        })
    }
}

// ---- the fixture -------------------------------------------------------------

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
            .prefix(&format!("fe-ws-{tag}-"))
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

    fn daemon(&self, extra: &[(&str, &str)]) -> Daemon {
        self.daemon_gen("1", extra)
    }

    /// Start the second enrolled principal first: one peer process is one
    /// principal, so a second principal is a second operating-system process,
    /// and the operator can only enrol it while it is alive. It publishes its
    /// pid, waits for the token the daemon issues it, runs one service of its
    /// own, and publishes the incarnation that service got.
    fn stranger(&self, gen: &str) -> Stranger {
        let pid_file = self.dir.join("stranger.pid");
        let inc_file = self.dir.join("stranger.inc");
        for p in [&pid_file, &inc_file] {
            let _ = std::fs::remove_file(p);
        }
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wire_streams_stranger_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FASTENV_WS_STRANGER", "1")
            .env("FASTENV_WS_SOCKET", &self.sock)
            .env("FASTENV_WS_TOKENS", self.dir.join(format!("tokens-{gen}")))
            .env("FASTENV_WS_PID_FILE", &pid_file)
            .env("FASTENV_WS_INC_FILE", &inc_file)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn the stranger");
        let deadline = Instant::now() + Duration::from_secs(30);
        let pid = loop {
            if let Ok(p) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = p.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(Instant::now() < deadline, "the stranger never started");
            std::thread::sleep(Duration::from_millis(20));
        };
        Stranger {
            child,
            pid,
            inc_file,
        }
    }

    /// Start a daemon over this fixture's state. Each daemon has its own token
    /// authority, so each generation writes its tokens to its own files and no
    /// caller can present a token the previous daemon issued.
    fn daemon_gen(&self, gen: &str, extra: &[(&str, &str)]) -> Daemon {
        let tokens = self.dir.join(format!("tokens-{gen}"));
        let _ = std::fs::remove_dir_all(&tokens);
        std::fs::create_dir_all(&tokens).unwrap();
        let ready = tokens.join("ready");
        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            "wire_streams_daemon_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_WS_DAEMON", "1")
        .env("FASTENV_WS_DIR", &self.dir)
        .env("FASTENV_WS_JOB", &self.job)
        .env("FASTENV_WS_SOCKET", &self.sock)
        .env("FASTENV_WS_TOKENS", &tokens)
        .env("FASTENV_WS_CLIENT_PID", std::process::id().to_string())
        .stdin(Stdio::null());
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn the daemon");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if ready.exists() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon never became ready; see its output above"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Daemon {
            child,
            tokens,
            sock: self.sock.clone(),
        }
    }

    /// Every raw segment file of the protected spool, with its mode.
    fn raw_spool_files(&self) -> Vec<(PathBuf, u32)> {
        let mut out = Vec::new();
        let root = self.dir.join("state").join("logs").join("raw");
        if let Ok(dirs) = std::fs::read_dir(&root) {
            for d in dirs.filter_map(Result::ok) {
                if let Ok(files) = std::fs::read_dir(d.path()) {
                    for f in files.filter_map(Result::ok) {
                        let mode = f
                            .metadata()
                            .map(|m| m.permissions().mode() & 0o7777)
                            .unwrap_or(0);
                        out.push((f.path(), mode));
                    }
                }
            }
        }
        out.sort();
        out
    }

    fn spool_dir_mode(&self) -> u32 {
        std::fs::metadata(self.dir.join("state").join("logs"))
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0)
    }
}

/// The second enrolled principal, as its own process.
struct Stranger {
    child: Child,
    pid: u32,
    inc_file: PathBuf,
}

impl Stranger {
    /// The incarnation of the service it ran. It is published only after the
    /// gate admitted every one of its own requests.
    fn incarnation(&self) -> IncarnationId {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(s) = std::fs::read_to_string(&self.inc_file) {
                if let Ok(i) = IncarnationId::parse(s.trim()) {
                    return i;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the stranger never ran its service; see its output above"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn kill(self) {}
}

impl Drop for Stranger {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Daemon {
    child: Child,
    tokens: PathBuf,
    sock: PathBuf,
}

impl Daemon {
    fn token(&self, principal: &str) -> String {
        std::fs::read_to_string(self.tokens.join(principal))
            .expect("the daemon issued a token")
            .trim()
            .to_owned()
    }

    /// A typed client with a stream transport: one connection for requests,
    /// one more for each stream it opens.
    fn client(&self, principal: &str) -> WireBackend<UnixTransport> {
        let t = UnixTransport::connect(&self.sock).expect("connect to the daemon");
        WireBackend::connect_with_token(t, &[1], &self.token(principal))
            .expect("negotiate version 1")
            .with_stream_dialer(Arc::new(UnixStreamDialer::new(&self.sock)))
    }

    /// A stream connection this test drives by hand: it writes the open line
    /// and then reads, or deliberately does not read, the frames.
    fn raw_stream(&self, principal: &str, mut open: Value) -> RawStream {
        open["token"] = Value::String(self.token(principal));
        let s = UnixStream::connect(&self.sock).expect("connect to the daemon");
        let mut w = s.try_clone().unwrap();
        let mut line = open.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).expect("write the open");
        w.flush().unwrap();
        RawStream {
            socket: s.try_clone().unwrap(),
            r: BufReader::new(s),
        }
    }

    /// Ask the daemon to revoke a principal's token the way an operator does:
    /// the revocation record is made durable and the connection list is not
    /// touched, which is the state a stream's own recheck is what defends.
    fn revoke_out_of_band(&self, principal: &str) {
        std::fs::write(self.tokens.join(format!("revoke-{principal}")), "now").unwrap();
    }

    /// The processor time this daemon process and its threads have used, as
    /// the kernel accounts it. It is how a stalled reader's cost in CPU is
    /// measured, which memory bounds alone would not catch.
    fn cpu_time(&self) -> Duration {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.child.id()))
            .expect("the daemon's stat");
        // utime and stime are fields 14 and 15, counted after the comm field,
        // which may itself contain spaces inside its parentheses.
        let after_comm = &stat[stat.rfind(')').expect("a comm field") + 1..];
        let f: Vec<&str> = after_comm.split_whitespace().collect();
        let ticks: u64 = f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap();
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        Duration::from_secs_f64(ticks as f64 / hz.max(1) as f64)
    }

    /// End the daemon the way a machine does: SIGKILL, no shutdown. `Drop`
    /// does the same, so a test that fails never leaves one running.
    fn kill(self) {}
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RawStream {
    socket: UnixStream,
    r: BufReader<UnixStream>,
}

impl RawStream {
    /// The reply to the open.
    fn reply(&mut self) -> Value {
        self.line().expect("a reply to the open")
    }

    fn line(&mut self) -> Option<Value> {
        let mut s = String::new();
        match self.r.read_line(&mut s) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&s).expect("a JSON frame")),
            Err(_) => None,
        }
    }

    /// Every frame still buffered, up to `limit` and a time bound.
    fn drain(&mut self, limit: usize, within: Duration) -> Vec<Value> {
        self.socket.set_read_timeout(Some(within)).unwrap();
        let mut out = Vec::new();
        while out.len() < limit {
            match self.line() {
                Some(v) => {
                    let end = v.get("end").is_some();
                    out.push(v);
                    if end {
                        break;
                    }
                }
                None => break,
            }
        }
        out
    }

    fn cancel(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Write);
    }
}

fn refusal_of(v: &Value) -> String {
    assert_eq!(v["ok"], json!(false), "expected a refusal: {v}");
    v["error"]["refusal"]["reason"]
        .as_str()
        .or_else(|| v["error"]["message"].as_str())
        .unwrap_or("")
        .to_owned()
}

fn succeeded(op: &Operation) -> &Value {
    match &op.state {
        OperationState::Succeeded { result } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

/// Drive one service from `create` to `activate`. Returns its session, its
/// incarnation and the host pid of the process that runs the entrypoint.
fn run_service(
    d: &Daemon,
    principal: &str,
    service: &str,
    first_request: u64,
    lines: usize,
    per_line_ms: u64,
) -> (SessionId, IncarnationId, u32) {
    run_spec(
        d,
        principal,
        service,
        first_request,
        spec(lines, per_line_ms),
    )
}

fn run_spec(
    d: &Daemon,
    principal: &str,
    service: &str,
    first_request: u64,
    spec: ServiceSpec,
) -> (SessionId, IncarnationId, u32) {
    let c = d.client(principal);
    let session = SessionId::parse(&uuid(first_request)).unwrap();
    let created = c
        .submit(&envelope(
            &session,
            first_request,
            None,
            None,
            service,
            Mutation::Create { spec },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    let prepared = c
        .submit(&envelope(
            &session,
            first_request + 1,
            Some(1),
            None,
            service,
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
            service,
            Mutation::Activate,
        ))
        .expect("activate");
    let pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;
    (session, inc, pid)
}

/// Read a stream until it ends or `within` passes. Returns the items and the
/// gaps it delivered.
fn drain_logs(s: &fastenv::backend::LogStream, within: Duration) -> (Vec<LogChunk>, Vec<String>) {
    let deadline = Instant::now() + within;
    let (mut items, mut gaps) = (Vec::new(), Vec::new());
    while Instant::now() < deadline {
        match s.next(Duration::from_millis(100)) {
            Next::Item(StreamItem::Item(c)) => items.push(c),
            Next::Item(StreamItem::LogGap {
                kind,
                at,
                earliest,
                bytes_lost,
            }) => gaps.push(format!(
                "{kind} at {}:{} earliest {}:{} lost {bytes_lost}",
                at.segment, at.offset, earliest.segment, earliest.offset
            )),
            Next::Item(StreamItem::Gap {
                snapshot_revision,
                earliest_cursor,
            }) => gaps.push(format!(
                "gap rev {snapshot_revision} at {earliest_cursor:?}"
            )),
            Next::Idle => {}
            Next::End(_) => break,
        }
    }
    (items, gaps)
}

fn drain_events(
    s: &fastenv::backend::EventStream,
    within: Duration,
) -> (Vec<Event>, Vec<(u64, Cursor)>) {
    let deadline = Instant::now() + within;
    let (mut items, mut gaps) = (Vec::new(), Vec::new());
    while Instant::now() < deadline {
        match s.next(Duration::from_millis(100)) {
            Next::Item(StreamItem::Item(e)) => items.push(e),
            Next::Item(StreamItem::Gap {
                snapshot_revision,
                earliest_cursor,
            }) => gaps.push((snapshot_revision, earliest_cursor)),
            Next::Item(StreamItem::LogGap { .. }) => {}
            Next::Idle => {}
            Next::End(_) => break,
        }
    }
    (items, gaps)
}

fn text_of(items: &[LogChunk]) -> String {
    items.iter().map(|c| c.text.as_str()).collect()
}

/// Read a log stream until it has carried `want` or `within` passes.
fn read_until(
    s: &fastenv::backend::LogStream,
    want: &str,
    within: Duration,
) -> (String, Vec<String>) {
    let deadline = Instant::now() + within;
    let (mut text, mut gaps) = (String::new(), Vec::new());
    while Instant::now() < deadline && !text.contains(want) {
        let (items, g) = drain_logs(s, Duration::from_millis(200));
        text.push_str(&text_of(&items));
        gaps.extend(g);
        if !gaps.is_empty() {
            break;
        }
    }
    (text, gaps)
}

/// The load average the host reports, for a failure message that says whether
/// the host was busy.
fn load_average() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|_| "unknown".into())
}

/// The highest `line-N` the workload's output carries so far, or zero.
fn highest_line(text: &str) -> u64 {
    text.match_indices("line-")
        .filter_map(|(i, _)| {
            let digits: String = text[i + 5..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            digits.parse::<u64>().ok()
        })
        .max()
        .unwrap_or(0)
}

/// Read a log stream until it has carried `want`, a gap arrives or the stream
/// ends. The wait is on progress and not on a wall-clock budget: the deadline
/// moves out each time new bytes arrive, so a loaded host that serves the
/// output slowly is waited for, and only `idle` without a single new byte, or
/// `cap` in all, is a failure.
fn read_until_progress(
    s: &fastenv::backend::LogStream,
    want: &str,
    idle: Duration,
    cap: Duration,
) -> (String, Vec<String>) {
    let hard = Instant::now() + cap;
    let mut deadline = Instant::now() + idle;
    let (mut text, mut gaps) = (String::new(), Vec::new());
    while Instant::now() < deadline.min(hard) && !text.contains(want) {
        let before = text.len();
        let (items, g) = drain_logs(s, Duration::from_millis(200));
        text.push_str(&text_of(&items));
        gaps.extend(g);
        if text.len() > before {
            deadline = Instant::now() + idle;
        }
        if !gaps.is_empty() {
            break;
        }
    }
    (text, gaps)
}

// ---- the daemon, re-executed from this binary -------------------------------

/// The daemon. It is not a test: it runs only when the harness above starts
/// this binary again with FASTENV_WS_DAEMON=1, and it never returns.
#[test]
fn wire_streams_daemon_helper() {
    if std::env::var("FASTENV_WS_DAEMON").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_WS_DIR").unwrap());
    let job = PathBuf::from(std::env::var_os("FASTENV_WS_JOB").unwrap());
    let sock = PathBuf::from(std::env::var_os("FASTENV_WS_SOCKET").unwrap());
    let tokens = PathBuf::from(std::env::var_os("FASTENV_WS_TOKENS").unwrap());
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    assert_ne!(uid, 0, "the version 1 server never runs as host root");
    let env_u64 = |k: &str, d: u64| -> u64 {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };

    let host = fixture::Host::new(&dir.join("host")).expect("the fixture host");
    let boot = host_boot_id().expect("boot id");
    let mut cfg = wire_server::Config::new(
        dir.join("state"),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.max_events = env_u64("FASTENV_WS_MAX_EVENTS", 4096) as usize;
    cfg.streams.max_per_principal = env_u64("FASTENV_WS_STREAM_MAX", 16) as usize;
    cfg.streams.outbox_bytes = env_u64("FASTENV_WS_OUTBOX", 64 * 1024);
    cfg.streams.recheck_every = Duration::from_millis(env_u64("FASTENV_WS_RECHECK_MS", 250));
    if std::env::var("FASTENV_WS_NO_CAPTURE").as_deref() != Ok("1") {
        let mut settings = Settings::new("grant-root");
        settings.max_segment_bytes = env_u64("FASTENV_WS_SEGMENT", 4096);
        settings.max_raw_bytes = env_u64("FASTENV_WS_MAX_RAW", 256 * 1024);
        settings.max_public_bytes = env_u64("FASTENV_WS_MAX_PUBLIC", 256 * 1024);
        settings.max_record_bytes = env_u64("FASTENV_WS_MAX_RECORD", 2048);
        settings.overlap_bytes = env_u64("FASTENV_WS_OVERLAP", 64);
        // The fingerprint set CCSD owns in the real system is this test's
        // fixture, registered as a keyed digest: the plaintext is consumed by
        // `register` and never stored.
        let mut f = Fingerprints::new(KEY);
        f.register(LEASE, SECRET.as_bytes()).expect("the lease");
        cfg.capture = Some(LogCapture {
            settings,
            // No monitor is enrolled here, so the only honest setting is the
            // profile that declares the unmonitored-output gap: it publishes
            // to the capture frontier and never claims complete coverage.
            monitoring: Monitoring::Declared,
            redactor: Redactor::new(f),
            spool_dir: None,
        });
    }
    #[cfg(debug_assertions)]
    {
        cfg.defeat = match std::env::var("FASTENV_WS_DEFEAT").as_deref() {
            Ok("no-recheck") => wire_server::Defeat::NoStreamRecheck,
            Ok("no-scope") => wire_server::Defeat::NoStreamScope,
            Ok("shared-offsets") => wire_server::Defeat::SharedLogOffsets,
            _ => wire_server::Defeat::None,
        };
    }
    let launcher = Arc::new(CapturingHold { dir: job.clone() });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");
    eprintln!("daemon: recovery {:?}", server.recovery());

    // The operator enrolls the two pinned host controllers and issues each one
    // job-scoped token. Authority never comes from a request field.
    let pid: u32 = std::env::var("FASTENV_WS_CLIENT_PID")
        .expect("FASTENV_WS_CLIENT_PID")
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
    // One peer process is one principal, so the second principal is a second
    // process the test started before this daemon and the operator enrols by
    // the identity the kernel reports for it now.
    let mut peers = vec![(CALLER, SERVICE, peer)];
    if let Ok(other) = std::env::var("FASTENV_WS_STRANGER_PID") {
        let pid: u32 = other.parse().unwrap();
        let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
            .expect("observe the stranger")
            .expect("the stranger is gone");
        peers.push((
            STRANGER,
            OTHER_SERVICE,
            Peer {
                uid,
                pid,
                start_time: seen.start_time,
                cgroup: seen.cgroup,
            },
        ));
    }
    let mut ids = BTreeMap::new();
    for (principal, service, peer) in &peers {
        let (principal, service) = (*principal, *service);
        server
            .authority()
            .enroll(Enrollment::controller(principal, peer, &boot))
            .expect("enroll");
        let issued = server
            .authority()
            .issue_root(principal, JOB, grant(service), None, None)
            .expect("issue a token");
        let tmp = tokens.join(format!("{principal}.tmp"));
        std::fs::write(&tmp, issued.token.expose()).unwrap();
        std::fs::rename(&tmp, tokens.join(principal)).unwrap();
        ids.insert(principal.to_owned(), issued.token_id);
    }

    // An operator's out-of-band revocation: the record is made durable and no
    // connection is torn down, which is the state an open stream's own
    // recheck is what defends against.
    {
        let journal = Arc::clone(server.journal());
        let tokens = tokens.clone();
        std::thread::spawn(move || loop {
            for (principal, tid) in &ids {
                let flag = tokens.join(format!("revoke-{principal}"));
                if flag.exists() {
                    let _ = std::fs::remove_file(&flag);
                    journal
                        .revoke_token(tid, "the operator revoked the job")
                        .expect("the revocation is durable");
                    std::fs::write(tokens.join(format!("revoked-{principal}")), "1").unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        });
    }

    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    std::fs::write(tokens.join("ready"), "1").unwrap();
    server.serve(listener).expect("serve");
}

/// The second enrolled principal. It is not a test: it runs only when the
/// harness starts this binary again with FASTENV_WS_STRANGER=1. It runs one
/// service of its own scope, publishes its incarnation, and then waits to be
/// killed, so its pinned identity stays the one the operator enrolled.
#[test]
fn wire_streams_stranger_helper() {
    if std::env::var("FASTENV_WS_STRANGER").as_deref() != Ok("1") {
        return;
    }
    let sock = PathBuf::from(std::env::var_os("FASTENV_WS_SOCKET").unwrap());
    let tokens = PathBuf::from(std::env::var_os("FASTENV_WS_TOKENS").unwrap());
    let pid_file = PathBuf::from(std::env::var_os("FASTENV_WS_PID_FILE").unwrap());
    let inc_file = PathBuf::from(std::env::var_os("FASTENV_WS_INC_FILE").unwrap());
    let tmp = pid_file.with_extension("tmp");
    std::fs::write(&tmp, std::process::id().to_string()).unwrap();
    std::fs::rename(&tmp, &pid_file).unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    // The daemon writes the tokens before it binds the socket, and `ready` after.
    let token = loop {
        if let Ok(t) = std::fs::read_to_string(tokens.join(STRANGER)) {
            if !t.trim().is_empty() && tokens.join("ready").exists() {
                break t.trim().to_owned();
            }
        }
        assert!(Instant::now() < deadline, "no token for the stranger");
        std::thread::sleep(Duration::from_millis(20));
    };
    let t = UnixTransport::connect(&sock).expect("connect to the daemon");
    let c = WireBackend::connect_with_token(t, &[1], &token).expect("negotiate version 1");
    let session = SessionId::parse(&uuid(0x5000)).unwrap();
    let created = c
        .submit(&envelope(
            &session,
            0x5000,
            None,
            None,
            OTHER_SERVICE,
            Mutation::Create { spec: spec(5, 0) },
        ))
        .expect("the stranger creates its service");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    let prepared = c
        .submit(&envelope(
            &session,
            0x5001,
            Some(1),
            None,
            OTHER_SERVICE,
            Mutation::Prepare,
        ))
        .expect("the stranger prepares");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    c.submit(&envelope(
        &session,
        0x5002,
        Some(1),
        Some(&inc),
        OTHER_SERVICE,
        Mutation::Activate,
    ))
    .expect("the stranger activates");
    let tmp = inc_file.with_extension("tmp");
    std::fs::write(&tmp, inc.to_string()).unwrap();
    std::fs::rename(&tmp, &inc_file).unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

// ---- the streams ------------------------------------------------------------

/// One real service's events and its redacted output both reach a socket
/// client, the public stream carries no credential in any shape, and the
/// protected spool still holds every shape in the clear under `0600` files in
/// a `0700` directory, reachable by no wire operation at all.
#[test]
fn one_real_service_streams_its_events_and_its_redacted_logs_to_a_socket_client() {
    let f = Fixture::new("happy");
    let d = f.daemon(&[]);
    let c = d.client(CALLER);
    let caps = c.capabilities().unwrap();
    assert!(caps.events, "the event stream is served");
    assert!(
        caps.logs,
        "a capture spool is configured, so logs are served"
    );

    let (_s, inc, pid) = run_service(&d, CALLER, SERVICE, 1, 40, 0);
    assert!(pid > 0);

    // The event stream replays this scope's whole history from the start of
    // the sequence, and every event it delivers belongs to this scope.
    let (events, status) = c
        .event_stream(
            &scope_of(SERVICE),
            Cursor(0),
            StreamRequest {
                buffer: 64,
                deadline: Duration::from_secs(5),
            },
        )
        .expect("open the event stream");
    let (items, gaps) = drain_events(&events, Duration::from_secs(4));
    assert!(gaps.is_empty(), "nothing was pruned: {gaps:?}");
    assert!(
        items.len() >= 6,
        "create, prepare and activate each journal an accepted and a result event: {items:?}"
    );
    assert!(
        items.iter().any(|e| e.kind == "lifecycle"),
        "the lifecycle moves are events: {items:?}"
    );
    for e in &items {
        if let Some(i) = &e.incarnation {
            assert_eq!(
                i, &inc,
                "an event of another incarnation reached this scope"
            );
        }
    }
    let last = status.event_cursor().expect("a durable cursor");
    assert_eq!(
        Some(last),
        items.last().map(|e| e.cursor),
        "the cursor a reader persists is the one of the last event it applied"
    );
    drop(events);

    // The log stream carries the workload's output, redacted.
    let (logs, log_status) = c
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest {
                buffer: 32,
                deadline: Duration::from_secs(10),
            },
        )
        .expect("open the log stream");
    let (text, gaps) = read_until(&logs, "line-35", Duration::from_secs(20));
    assert!(
        text.contains("line-1 padding") && text.contains("line-35 padding"),
        "the run reached the public stream (gaps {gaps:?}): {text:?}"
    );
    // The publication cut holds back the last record boundary and the last
    // `overlap_bytes` of what may be published, so a credential can never
    // straddle it and be half published. While the capture is open the tail
    // of the output is therefore not published, and nothing pretends it is.
    assert!(
        !text.contains("line-40 padding"),
        "the cut must hold the tail back while the capture is open: {text:?}"
    );
    assert!(
        !text.contains(SECRET),
        "the plain credential reached the public stream"
    );
    assert!(
        !text.contains(&base64_of(SECRET.as_bytes())),
        "the base64 credential reached the public stream"
    );
    let hex = SECRET.as_bytes().iter().fold(String::new(), |mut s, b| {
        s.push_str(&format!("{b:02x}"));
        s
    });
    assert!(
        !text.contains(&hex),
        "the hex credential reached the public stream"
    );
    assert!(
        log_status.public_cursor().is_some(),
        "a log reader persists the position just past what it was served"
    );
    drop(logs);

    // The protected spool is the monitor's, not the client's: every shape is
    // in it in the clear, the files are owner-only, and no wire operation
    // reads them.
    let raw = f.raw_spool_files();
    assert!(!raw.is_empty(), "the capture wrote raw segments");
    let mut raw_bytes = String::new();
    for (p, mode) in &raw {
        assert_eq!(*mode, 0o600, "{} is not owner-only", p.display());
        let mut s = String::new();
        File::open(p).unwrap().read_to_string(&mut s).unwrap();
        raw_bytes.push_str(&s);
    }
    assert_eq!(
        f.spool_dir_mode(),
        0o700,
        "the spool directory is owner-only"
    );
    assert!(
        raw_bytes.contains(SECRET),
        "the protected spool must still hold the credential for the monitor"
    );

    // A raw position is not a public position. Presented to the log stream it
    // is refused by name, and never answered with the public bytes that
    // happen to sit at that number.
    let mut s = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "logs", "incarnation": inc,
               "from": {"segment": 1, "offset": 0}}),
    );
    let reply = s.reply();
    assert!(
        refusal_of(&reply).contains("unknown-public-segment"),
        "a raw segment number must be refused by name: {reply}"
    );

    // There is no wire operation that reads a raw byte at all.
    let mut s = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "raw_logs", "incarnation": inc}),
    );
    let reply = s.reply();
    assert_eq!(refusal_of(&reply), "token-invalid", "{reply}");
    let mut s = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "logs", "incarnation": inc, "raw": true}),
    );
    let reply = s.reply();
    assert!(
        refusal_of(&reply).contains("stream-field-unknown"),
        "an unknown field on a stream open is refused by name: {reply}"
    );
    d.kill();
}

/// A reader that persisted its cursors resumes both streams on the next daemon
/// after the old one was killed, with no duplicate and no silent hole: the
/// bytes continue exactly where they stopped, and the capture that did not
/// survive the restart is an explicit marker in the public stream.
#[test]
fn a_reader_resumes_its_durable_cursors_on_the_daemon_that_replaces_a_killed_one() {
    let f = Fixture::new("restart");
    let d = f.daemon(&[("FASTENV_WS_SEGMENT", "1024")]);
    let c = d.client(CALLER);
    let (_s, inc, pid) = run_service(&d, CALLER, SERVICE, 1, 30, 0);

    let (events, event_status) = c
        .event_stream(
            &scope_of(SERVICE),
            Cursor(0),
            StreamRequest {
                buffer: 16,
                deadline: Duration::from_secs(5),
            },
        )
        .expect("open the event stream");
    let (first_events, _) = drain_events(&events, Duration::from_secs(3));
    assert!(!first_events.is_empty());
    let event_cursor = event_status.event_cursor().expect("a durable event cursor");
    drop(events);

    let (logs, log_status) = c
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest {
                buffer: 4,
                deadline: Duration::from_secs(10),
            },
        )
        .expect("open the log stream");
    let (before, gaps) = read_until(&logs, "line-5", Duration::from_secs(20));
    assert!(gaps.is_empty(), "nothing was pruned yet: {gaps:?}");
    assert!(before.contains("line-1 padding"), "{before:?}");
    let log_cursor = log_status.public_cursor().expect("a durable log cursor");
    drop(logs);

    // The machine stops. The job keeps running; the daemon does not.
    d.kill();
    assert!(
        fastenv::recovery::observe_proc(Path::new("/proc"), pid)
            .unwrap()
            .is_some(),
        "the job outlives the daemon"
    );

    let d2 = f.daemon_gen("2", &[("FASTENV_WS_SEGMENT", "1024")]);
    let c2 = d2.client(CALLER);
    // The event stream resumes from the cursor the reader persisted: every
    // event it now delivers is past it, so nothing is replayed twice.
    let (events, _) = c2
        .event_stream(
            &scope_of(SERVICE),
            event_cursor,
            StreamRequest {
                buffer: 16,
                deadline: Duration::from_secs(4),
            },
        )
        .expect("resume the event stream");
    let (after_events, gaps) = drain_events(&events, Duration::from_secs(3));
    assert!(gaps.is_empty(), "the events were all retained: {gaps:?}");
    for e in &after_events {
        assert!(
            e.cursor > event_cursor,
            "an event at or before the persisted cursor was replayed: {e:?}"
        );
    }
    drop(events);

    // The log stream resumes at the public position the reader persisted. The
    // bytes continue there: no line is served twice and none is skipped.
    let (logs, _) = c2
        .log_stream(
            &inc,
            log_cursor,
            None,
            StreamRequest {
                buffer: 32,
                deadline: Duration::from_secs(10),
            },
        )
        .expect("resume the log stream");
    let (after, gaps) = drain_logs(&logs, Duration::from_secs(10));
    let after = text_of(&after);
    let whole = format!("{before}{after}");
    assert!(!after.is_empty(), "the resumed read produced nothing");
    // The resume did not rewind: not one byte of what the first daemon already
    // served comes back on the second one's stream.
    for i in 1..=5 {
        let line = format!("line-{i} padding-padding-padding\n");
        assert!(
            !after.contains(&line),
            "{line:?} was already served before the restart and came back"
        );
    }
    for i in 1..=5 {
        let line = format!("line-{i} padding-padding-padding\n");
        assert_eq!(
            whole.matches(&line).count(),
            1,
            "{line:?} was served {} times across the restart",
            whole.matches(&line).count()
        );
    }
    // The capture that did not survive the restart is a marker in the public
    // stream naming the raw position, never silence and never the lost bytes.
    assert!(
        whole.contains("[fastenv: gap restart at segment") || after.contains("[fastenv: gap"),
        "the restart loss must be explicit in the public stream: {gaps:?} {after:?}"
    );
    d2.kill();
}

/// A job reads ended only once the output still in its pipe is in the spool: a daemon killed right
/// after it reports the end has lost none of it. Here a child the fixture's simulated cgroup does not
/// hold keeps the pipe and prints after the entrypoint exits.
#[test]
fn a_job_reported_ended_has_its_last_output_in_the_spool() {
    last_output_survives_the_end("flush", "exit 0", false);
}

/// The same for a job a `stop` ends.
#[test]
fn a_stopped_job_has_its_last_output_in_the_spool() {
    last_output_survives_the_end("flush-stop", "exec sleep 300", true);
}

fn last_output_survives_the_end(tag: &str, then: &str, stop: bool) {
    let f = Fixture::new(tag);
    let d = f.daemon(&[]);
    let mut last_words = spec(0, 0);
    last_words.command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("echo first; (sleep 2; echo the-last-words) & {then}"),
    ];
    let (session, inc, _pid) = run_spec(&d, CALLER, SERVICE, 1, last_words);
    let c = d.client(CALLER);
    if stop {
        // The shell has started its child once it is the `sleep`.
        std::thread::sleep(Duration::from_millis(300));
        let stopped = c
            .submit(&envelope(
                &session,
                9,
                Some(1),
                Some(&inc),
                SERVICE,
                Mutation::Stop { grace_secs: 0 },
            ))
            .expect("stop");
        succeeded(&stopped);
    }
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = c.snapshot(&scope_of(SERVICE)).expect("a snapshot");
        let row = serde_json::to_value(&snapshot).expect("a snapshot value");
        if row["services"][0]["lifecycle"] == json!("exited") {
            break;
        }
        assert!(Instant::now() < until, "the job never read ended: {row}");
        std::thread::sleep(Duration::from_millis(20));
    }
    d.kill();

    let d2 = f.daemon_gen("2", &[]);
    let (logs, _) = d2
        .client(CALLER)
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest {
                buffer: 8,
                deadline: Duration::from_secs(10),
            },
        )
        .expect("open the log stream");
    let (items, gaps) = drain_logs(&logs, Duration::from_secs(10));
    let text = text_of(&items);
    assert!(
        text.contains("first\n") && text.contains("the-last-words\n"),
        "{text:?} {gaps:?}"
    );
    d2.kill();
}

/// Retention that overtakes a reader is an explicit gap naming the earliest
/// position still retained, and the reader is never served other bytes in
/// place of the ones it asked for. A raw segment retained out before it was
/// scanned is a rotation marker in the public stream.
#[test]
fn retention_and_rotation_are_explicit_gaps_and_never_other_bytes() {
    // One reader opens at the start of the retained stream and keeps the
    // position it was first served from. That position is retained when it is
    // handed over, which is what makes the refusal below a retention gap and
    // not a bad request. It is behind retention at the end of the run only
    // when publication goes on past it by more than the public bound (1024)
    // plus one segment (512). Under load the reader can be served so late that
    // its first position is already inside the last retained window: in the
    // integration batch of 13 December 2026 it was first served at line-173,
    // which retention rightly kept. That run proves nothing about retention,
    // so the scenario starts again on a fresh daemon, never with a weaker
    // check. A product that never prunes, or serves only the tail, fails every
    // attempt.
    const ATTEMPTS: usize = 5;
    let mut early = None;
    let mut first_lines = Vec::new();
    for attempt in 1..=ATTEMPTS {
        let f = Fixture::new(&format!("retention-{attempt}"));
        // A tiny public bound and tiny segments, so publishing prunes behind a
        // reader that has not kept up.
        let d = f.daemon(&[
            ("FASTENV_WS_SEGMENT", "512"),
            ("FASTENV_WS_MAX_PUBLIC", "1024"),
            ("FASTENV_WS_MAX_RAW", "65536"),
        ]);
        // The workload prints slowly, so publication runs beside it and the
        // public stream's own bound is reached many times over.
        let (_s, inc, _pid) = run_service(&d, CALLER, SERVICE, 1, 200, 10);
        let (logs, _) = d
            .client(CALLER)
            .log_stream(
                &inc,
                LogCursor {
                    segment: 0,
                    offset: 0,
                },
                None,
                StreamRequest {
                    buffer: 2,
                    deadline: Duration::from_secs(5),
                },
            )
            .expect("open the log stream");
        // The first whole `line-N ` a chunk holds, so a number cut at the
        // chunk's end is never read short.
        let line_of = |c: &LogChunk| {
            c.text
                .split("line-")
                .skip(1)
                .find_map(|rest| rest.split_once(' ')?.0.parse::<usize>().ok())
        };
        // Read on until some chunk names a line: every chunk after the first
        // lies past it, so the first line named bounds the first position from
        // above, preamble or not.
        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut first, mut line) = (None, None);
        while Instant::now() < deadline && line.is_none() {
            let (got, _) = drain_logs(&logs, Duration::from_millis(500));
            for c in got {
                line = line.or_else(|| line_of(&c));
                first.get_or_insert(c.at);
            }
        }
        drop(logs);
        // A reader served nothing that names a line in that time (its stream
        // ends after 5 s) is as inconclusive as one served late.
        first_lines.push(line);
        // 80 lines of about 34 bytes each still follow line-120: well past the
        // 1536 bytes that put its segment behind retention.
        if let (Some(first), Some(line)) = (first, line) {
            if line <= 120 {
                early = Some((f, d, inc, first));
                break;
            }
        }
    }
    let (_f, d, inc, behind) = early.unwrap_or_else(|| {
        panic!(
            "in {ATTEMPTS} runs the first reader was never served a position early enough \
             for retention to pass it: first line served in each run {first_lines:?}"
        )
    });
    let c = d.client(CALLER);

    // Another reader drives publication to the end of the run, which prunes
    // the public segments the first position is in. It reads to the last
    // line publication will release while the workload sleeps: the daemon
    // here holds back the last FASTENV_WS_OVERLAP (64) bytes of a capture
    // that is still open, which is all of line-200 and the end of line-199,
    // so line-198 is the last one published. Once it is read, nothing is
    // left to publish and nothing more is pruned. (Waiting for line-200, as
    // `tests-flaky-under-load-round-two` did, never ended: it ran out its
    // 30 s, or stopped at a gap with publication still running.)
    //
    // Under load the workload can outrun this reader by more than the 1024
    // byte public bound between two of its turns. Retention then prunes the
    // reader's own position, and its stream ends with a public-pruned gap.
    // The protocol's answer to that gap is to resume at the earliest position
    // it names, which is what a client does. Stopping at that gap left
    // publication unfinished, so the workload published on and pruned the
    // position the gap below names before it was resumed.
    const LAST_PUBLISHED: &str = "line-198 ";
    let mut text = String::new();
    let mut from = LogCursor {
        segment: 0,
        offset: 0,
    };
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until && !text.contains(LAST_PUBLISHED) {
        let (ahead, _) = c
            .log_stream(
                &inc,
                from,
                None,
                StreamRequest {
                    buffer: 32,
                    deadline: Duration::from_secs(20),
                },
            )
            .expect("open the second log stream");
        loop {
            match ahead.next(Duration::from_millis(100)) {
                Next::Item(StreamItem::Item(chunk)) => text.push_str(&chunk.text),
                Next::Item(StreamItem::LogGap { kind, earliest, .. }) => {
                    assert_eq!(kind, "public-pruned", "the only gap here is retention");
                    from = earliest;
                }
                Next::Item(_) | Next::Idle => {}
                Next::End(_) => break,
            }
            if text.contains(LAST_PUBLISHED) || Instant::now() >= until {
                break;
            }
        }
    }
    assert!(
        text.contains(LAST_PUBLISHED),
        "the second reader read publication to its end"
    );

    // The position the first reader held is behind retention now. It is
    // refused by name, with the earliest position it may resume at.
    let mut s = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "logs", "incarnation": inc,
               "from": {"segment": behind.segment, "offset": behind.offset},
               "stream": {"buffer": 8, "deadline_ms": 3000}}),
    );
    let reply = s.reply();
    assert_eq!(
        reply["ok"],
        json!(true),
        "the open itself is not a refusal: retention is a gap, not a bad request: {reply}"
    );
    let frames = s.drain(32, Duration::from_secs(8));
    let gap = frames
        .iter()
        .find_map(|f| f.get("log_gap").cloned())
        .unwrap_or_else(|| panic!("a position behind retention is an explicit gap: {frames:?}"));
    assert_eq!(gap["kind"], json!("public-pruned"), "{gap}");
    assert!(
        !frames.iter().any(|f| f.get("item").is_some()),
        "a reader behind retention is served no bytes at all, least of all other ones: {frames:?}"
    );
    // The gap names what the capture recorded as lost, by kind and position:
    // the rotation of the raw segments retention took, with no byte of them.
    let recorded = gap["recorded"].as_array().cloned().unwrap_or_default();
    assert!(
        recorded.iter().any(|r| r["kind"] == json!("rotation")),
        "the gap names the rotation the capture recorded: {gap}"
    );
    assert!(
        !gap.to_string().contains("padding-padding"),
        "a gap record carries no bytes of what was lost: {gap}"
    );

    // Resuming where the gap said is served, and what it serves is that
    // position's own bytes: the gap was a refusal to guess, not a silent reset.
    let seg = gap["earliest"]["segment"]
        .as_u64()
        .expect("the gap names where to resume");
    let off = gap["earliest"]["offset"].as_u64().unwrap();
    assert!(
        (seg, off) > (behind.segment, behind.offset),
        "the earliest retained position is past the one that was pruned"
    );
    let (resumed, _) = c
        .log_stream(
            &inc,
            LogCursor {
                segment: seg,
                offset: off,
            },
            None,
            StreamRequest {
                buffer: 8,
                deadline: Duration::from_secs(5),
            },
        )
        .expect("resume at the earliest retained position");
    let (items, resumed_gaps) = drain_logs(&resumed, Duration::from_secs(3));
    assert_eq!(
        items.first().map(|c| (c.at.segment, c.at.offset)),
        Some((seg, off)),
        "the resumed read starts exactly where the gap said: gaps {resumed_gaps:?}"
    );
    assert!(
        !text.is_empty(),
        "the reader that kept up was served the retained stream"
    );
    d.kill();
}

/// A token revoked while a stream is open ends it by name, and no further
/// stream opens on that token at all.
#[test]
fn a_revocation_ends_an_open_stream_and_closes_the_gate_behind_it() {
    let f = Fixture::new("revoke");
    let d = f.daemon(&[("FASTENV_WS_RECHECK_MS", "100")]);
    let c = d.client(CALLER);
    // A slow workload, so there are always more bytes the stream would carry.
    let (_s, inc, _pid) = run_service(&d, CALLER, SERVICE, 1, 100, 100);

    let (logs, status) = c
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest {
                buffer: 8,
                deadline: Duration::from_secs(30),
            },
        )
        .expect("open the log stream");
    let (early, _) = read_until(&logs, "line-3", Duration::from_secs(15));
    assert!(
        early.contains("line-1"),
        "the stream was serving: {early:?}"
    );

    d.revoke_out_of_band(CALLER);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tail = String::new();
    let mut ended = None;
    while Instant::now() < deadline {
        match logs.next(Duration::from_millis(100)) {
            Next::Item(StreamItem::Item(c)) => tail.push_str(&c.text),
            Next::Item(_) => {}
            Next::Idle => {}
            Next::End(e) => {
                ended = Some(e);
                break;
            }
        }
    }
    assert_eq!(
        ended,
        Some(StreamEnd::Revoked),
        "a revoked token's stream ends as revoked"
    );
    let (reason, note) = status.end().expect("the end reason reached the reader");
    assert_eq!(reason, StreamEnd::Revoked);
    assert!(
        note.contains("grant-revoked"),
        "the stream says why it ended: {note:?}"
    );

    // And the gate is closed behind it: nothing opens on that token again.
    let err = c
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest::default(),
        )
        .expect_err("a revoked token opens nothing");
    match err {
        BackendError::Refused(r) => assert_eq!(r.reason, "grant-revoked"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    d.kill();
}

/// One reader that never drains its connection is bounded and never blocks
/// another: the stalled stream stops reading its source, keeps its cursor,
/// ends at its deadline and gives its capacity back, while a second reader
/// completes the whole stream and the daemon goes on answering requests.
#[test]
fn one_stalled_reader_is_bounded_while_another_completes() {
    let f = Fixture::new("stall");
    let d = f.daemon(&[
        ("FASTENV_WS_OUTBOX", "2048"),
        ("FASTENV_WS_STREAM_MAX", "3"),
        ("FASTENV_WS_SEGMENT", "1024"),
        ("FASTENV_WS_MAX_RAW", "1048576"),
        ("FASTENV_WS_MAX_PUBLIC", "1048576"),
    ]);
    let c = d.client(CALLER);
    // A run far larger than the outbox and the bounded socket buffer
    // together, so what the stalled reader holds is visibly a bound and not
    // the whole thing.
    let (_s, inc, _pid) = run_service(&d, CALLER, SERVICE, 1, 1000, 0);

    // The stalled reader: it opens a stream with a short deadline and then
    // reads nothing at all.
    let stalled_deadline = Duration::from_millis(2000);
    let mut stalled = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "logs", "incarnation": inc,
               "from": {"segment": 0, "offset": 0},
               "stream": {"buffer": 32, "deadline_ms": 2000}}),
    );
    let opened = stalled.reply();
    assert_eq!(opened["ok"], json!(true), "{opened}");
    let stalled_at = Instant::now();
    // The stalled reader resumes reading only once its stream has certainly
    // ended, so what it holds is what one stalled reader cost, not what it
    // was served while it drained. It resumes on its own thread, inside the
    // server's END_GRACE (2 s) after the deadline: a stream that has ended
    // goes on trying to deliver its end frame for that long and then closes
    // the connection, so a reader that resumes later sees only the close.
    // Resuming after the second reader finished, as this test did, put the
    // resume past the grace whenever that read took over about 2 s, which
    // under load it did, and the end frame was never delivered.
    let stalled_reader = std::thread::spawn(move || {
        while stalled_at.elapsed() < stalled_deadline + Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(50));
        }
        stalled.drain(4096, Duration::from_secs(10))
    });
    std::thread::sleep(Duration::from_millis(300));

    // While it stalls, another reader reads the same output to the end.
    let (logs, _) = c
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest {
                buffer: 32,
                deadline: Duration::from_secs(120),
            },
        )
        .expect("open the second log stream");
    let (text, gaps) = read_until_progress(
        &logs,
        "line-990",
        Duration::from_secs(60),
        Duration::from_secs(600),
    );
    assert!(
        text.contains("line-990"),
        "the second reader completed while the first stalled (gaps {gaps:?}, \
         reached line {}, load {})",
        highest_line(&text),
        load_average()
    );
    drop(logs);

    // The daemon is still answering requests, so nothing was blocked on the
    // reader that is not reading.
    let snap = c.snapshot(&scope_of(SERVICE)).expect("the daemon answers");
    assert_eq!(snap.services.len(), 1);

    // The stalled stream is bounded: it ends at its own deadline, and what it
    // buffered is finite.
    let frames = stalled_reader.join().expect("the stalled reader's thread");
    let end = frames
        .last()
        .cloned()
        .unwrap_or_else(|| json!({"end": {"reason": "none"}}));
    assert_eq!(
        end["end"]["reason"],
        json!("deadline"),
        "a reader that never drained ends at its deadline: {end}"
    );
    let bytes: usize = frames.iter().map(|f| f.to_string().len()).sum();
    let printed = 1000 * "line-1000 padding-padding-padding\n".len();
    assert!(
        bytes < printed / 2,
        "a stalled reader held {bytes} of the {printed} bytes the run printed: \
         the outbox and the socket buffer are the bound"
    );
    assert!(
        !frames
            .iter()
            .filter_map(|f| f["item"]["text"].as_str())
            .any(|t| t.contains("line-990")),
        "the stalled reader was not served the whole run: its source stopped"
    );

    // Its slot and its charge went back when it ended: the principal can open
    // the bounded number of streams again.
    // A slot is released when the daemon's stream thread ends and drops it,
    // which is after the client has seen that stream's end frame or dropped
    // its socket. Under load the release landed after the opens below
    // (`tests-flaky-under-load-round-two`: "caller already holds 3 open
    // streams"), so a refusal by stream-limit is retried until the release
    // lands, within a bound. Any other answer, or no release in time, fails.
    // The retry is the correct client: the release happens on the server's
    // thread after the last byte it writes, so no frame the client reads can
    // order it, and the cancel below waits for its release the same way.
    let mut open = Vec::new();
    for i in 0..3 {
        let released_by = Instant::now() + Duration::from_secs(5);
        let (s, r) = loop {
            let mut s = d.raw_stream(
                CALLER,
                json!({"protocol": 1, "query": "events", "scope": scope_of(SERVICE),
                       "after": 0, "stream": {"buffer": 1, "deadline_ms": 4000}}),
            );
            let r = s.reply();
            if r["ok"] == json!(true)
                || !refusal_of(&r).contains("stream-limit")
                || Instant::now() >= released_by
            {
                break (s, r);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(r["ok"], json!(true), "stream {i} did not open: {r}");
        open.push(s);
    }
    let mut over = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "events", "scope": scope_of(SERVICE), "after": 0}),
    );
    let refused = over.reply();
    assert!(
        refusal_of(&refused).contains("stream-limit"),
        "the per-principal stream bound is the server's: {refused}"
    );
    // A reader that cancels gives its slot back at once.
    open[0].cancel();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reopened = false;
    while Instant::now() < deadline && !reopened {
        let mut s = d.raw_stream(
            CALLER,
            json!({"protocol": 1, "query": "events", "scope": scope_of(SERVICE),
                   "after": 0, "stream": {"buffer": 1, "deadline_ms": 1000}}),
        );
        if s.reply()["ok"] == json!(true) {
            reopened = true;
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    assert!(reopened, "a cancelled stream's slot is released");
    d.kill();
}

/// A stalled reader costs bounded processor time as well as bounded memory.
/// The server stops reading the source when the outbox is full, and then waits
/// for the reader to drain instead of turning again at once: a reader that
/// never drains must not be able to spend a core for the whole deadline of its
/// stream.
#[test]
fn a_stalled_reader_costs_no_processor_time_while_it_holds_its_stream() {
    let f = Fixture::new("stallcpu");
    let d = f.daemon(&[
        ("FASTENV_WS_OUTBOX", "2048"),
        ("FASTENV_WS_SEGMENT", "1024"),
    ]);
    let c = d.client(CALLER);
    // The workload prints its whole run and then sleeps, so once the output is
    // captured nothing but the stream under test is doing any work.
    let (_s, inc, _pid) = run_service(&d, CALLER, SERVICE, 1, 500, 0);
    let (logs, _) = c
        .log_stream(
            &inc,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            // The reading stream's own deadline is generous: a loaded host that
            // serves the output slowly must not end it before the line the
            // test waits for (a 10 s deadline ended it at line 62 of 500 at
            // load 32). The stalled stream below keeps its short deadline.
            StreamRequest {
                buffer: 32,
                deadline: Duration::from_secs(120),
            },
        )
        .expect("open a draining log stream");
    let (text, _) = read_until_progress(
        &logs,
        "line-400",
        Duration::from_secs(60),
        Duration::from_secs(600),
    );
    assert!(
        text.contains("line-400"),
        "there is output to stall on (reached line {}, load {})",
        highest_line(&text),
        load_average()
    );
    drop(logs);

    // Now one stream that is never read, over a window long enough that a busy
    // loop would be unmistakable.
    let window = Duration::from_secs(3);
    let before = d.cpu_time();
    let mut stalled = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "logs", "incarnation": inc,
               "from": {"segment": 0, "offset": 0},
               "stream": {"buffer": 32, "deadline_ms": 5000}}),
    );
    let opened = stalled.reply();
    assert_eq!(opened["ok"], json!(true), "{opened}");
    let at = Instant::now();
    while at.elapsed() < window {
        std::thread::sleep(Duration::from_millis(100));
    }
    let spent = d.cpu_time() - before;
    // A loop that turned again at once would spend the whole window on a core.
    // Waiting for the reader to drain costs a poll every 25 ms instead.
    assert!(
        spent < window / 4,
        "a stalled reader spent {spent:?} of processor time over a {window:?} stall: \
         the server must wait for it to drain, not spin"
    );
    // And it is still the bounded, undiscarded stream it was: it ends at its
    // own deadline with its frames still queued for it.
    let frames = stalled.drain(4096, Duration::from_secs(10));
    assert!(
        !frames.is_empty(),
        "the stall held frames for the reader, not nothing"
    );
    d.kill();
}

/// An event cursor older than what the journal retains is an explicit gap
/// naming the revision to reconcile a snapshot from and the earliest cursor to
/// resume at, and never a silent resume somewhere else.
#[test]
fn an_event_cursor_behind_retention_is_a_gap_with_a_snapshot_to_reconcile() {
    let f = Fixture::new("eventgap");
    // A retention budget of a handful of events, so a cursor of 1 falls out of
    // it as soon as the lifecycle runs.
    let d = f.daemon(&[
        ("FASTENV_WS_MAX_EVENTS", "4"),
        ("FASTENV_WS_NO_CAPTURE", "1"),
    ]);
    let c = d.client(CALLER);
    let caps = c.capabilities().unwrap();
    assert!(caps.events);
    assert!(
        !caps.logs,
        "a daemon with no capture spool advertises no log stream"
    );
    let (_s, inc, _p) = run_service(&d, CALLER, SERVICE, 1, 1, 0);
    // And it refuses the open by name, rather than serving an empty stream
    // that would read as "this job printed nothing".
    let mut s = d.raw_stream(
        CALLER,
        json!({"protocol": 1, "query": "logs", "incarnation": inc,
               "from": {"segment": 0, "offset": 0}}),
    );
    let reply = s.reply();
    assert!(
        refusal_of(&reply).contains("stream-not-served"),
        "a daemon with no capture spool refuses a log stream by name: {reply}"
    );

    let (events, _) = c
        .event_stream(
            &scope_of(SERVICE),
            Cursor(1),
            StreamRequest {
                buffer: 8,
                deadline: Duration::from_secs(4),
            },
        )
        .expect("open the event stream");
    let (items, gaps) = drain_events(&events, Duration::from_secs(3));
    assert!(
        items.is_empty(),
        "nothing is served before the gap is declared: {items:?}"
    );
    let (revision, earliest) = *gaps.first().expect("an explicit gap");
    assert!(revision > 0, "the gap names the revision to reconcile from");
    assert!(
        earliest > Cursor(1),
        "the gap names where the stream resumes"
    );

    // The reader reconciles a snapshot and resumes exactly there.
    let snap = c.snapshot(&scope_of(SERVICE)).expect("a snapshot");
    assert_eq!(snap.services.len(), 1, "the snapshot is this scope's");
    let (resumed, _) = c
        .event_stream(
            &scope_of(SERVICE),
            Cursor(earliest.0 - 1),
            StreamRequest {
                buffer: 8,
                deadline: Duration::from_secs(4),
            },
        )
        .expect("resume at the earliest retained cursor");
    let (items, gaps) = drain_events(&resumed, Duration::from_secs(3));
    assert!(gaps.is_empty(), "the resumed stream has no gap: {gaps:?}");
    assert!(
        items.iter().all(|e| e.cursor >= earliest),
        "the resumed stream starts at the earliest retained cursor"
    );

    // A cursor past the head of the sequence is refused, never answered with
    // an empty stream that would look like "nothing has happened".
    let err = c
        .event_stream(
            &scope_of(SERVICE),
            Cursor(snap.cursor.0 + 1000),
            StreamRequest::default(),
        )
        .expect_err("a cursor from the future opens nothing");
    match err {
        BackendError::Refused(r) => assert!(
            r.reason.contains("cursor"),
            "a cursor ahead of the head is refused by name: {r:?}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
    d.kill();
}

/// A stream is scoped by the principal the gate authenticated and the scope
/// its grant holds. Another principal's scope is refused at the open, and
/// another principal's incarnation is not readable at all.
#[test]
fn a_stream_is_refused_outside_the_principal_and_scope_its_grant_holds() {
    let f = Fixture::new("scope");
    let stranger = f.stranger("1");
    let d = f.daemon(&[("FASTENV_WS_STRANGER_PID", &stranger.pid.to_string())]);
    let theirs = stranger.incarnation();
    let (_s, mine, _p) = run_service(&d, CALLER, SERVICE, 1, 5, 0);
    assert_ne!(mine, theirs);

    let c = d.client(CALLER);
    // A scope the grant does not hold is refused by the gate.
    let err = c
        .event_stream(
            &scope_of(OTHER_SERVICE),
            Cursor(0),
            StreamRequest::default(),
        )
        .expect_err("another service's events open nothing");
    match err {
        BackendError::Refused(r) => assert_eq!(r.reason, "scope-denied"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    // Another principal's incarnation is denied, and the refusal says nothing
    // about whether it exists.
    let err = c
        .log_stream(
            &theirs,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest::default(),
        )
        .expect_err("another principal's logs open nothing");
    match err {
        BackendError::Refused(r) => assert_eq!(r.reason, "scope-denied"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let gone = IncarnationId::parse(&uuid(0xdead)).unwrap();
    let err = c
        .log_stream(
            &gone,
            LogCursor {
                segment: 0,
                offset: 0,
            },
            None,
            StreamRequest::default(),
        )
        .expect_err("an incarnation that does not exist opens nothing");
    match err {
        BackendError::Refused(r) => assert_eq!(
            r.reason, "scope-denied",
            "an unknown incarnation is denied exactly as another principal's is"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }

    // Each principal's own event stream carries its own incarnation only.
    let (mine_events, _) = c
        .event_stream(
            &scope_of(SERVICE),
            Cursor(0),
            StreamRequest {
                buffer: 64,
                deadline: Duration::from_secs(4),
            },
        )
        .expect("open my event stream");
    let (items, _) = drain_events(&mine_events, Duration::from_secs(3));
    assert!(!items.is_empty());
    assert!(
        items
            .iter()
            .filter_map(|e| e.incarnation.as_ref())
            .all(|i| i == &mine),
        "another principal's incarnation reached this stream: {items:?}"
    );
    stranger.kill();
    d.kill();
}

// ---- the defeat runs --------------------------------------------------------

/// Remove the mid-flight authority check. The open is admitted once and the
/// stream then keeps serving bytes the workload printed after the token was
/// revoked. With the check on, the stream ends as `grant-revoked` and those
/// bytes never reach it.
#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_mid_flight_recheck_a_revoked_token_keeps_reading() {
    // Lines past the last one served at revocation that prove new output is
    // being served: more than the stream's buffer of 8, so it cannot be a
    // queue left over from before the revocation.
    const AFTER_REVOCATION_LINES: u64 = 20;
    let after_revocation = |defeat: &str| -> (bool, Option<StreamEnd>) {
        let f = Fixture::new(&format!("norecheck-{defeat}"));
        let d = f.daemon(&[
            ("FASTENV_WS_DEFEAT", defeat),
            ("FASTENV_WS_RECHECK_MS", "100"),
        ]);
        let c = d.client(CALLER);
        let (_s, inc, _pid) = run_service(&d, CALLER, SERVICE, 1, 100, 100);
        let (logs, _) = c
            .log_stream(
                &inc,
                LogCursor {
                    segment: 0,
                    offset: 0,
                },
                None,
                StreamRequest {
                    buffer: 8,
                    deadline: Duration::from_secs(120),
                },
            )
            .expect("open the log stream");
        let (early, _) = read_until_progress(
            &logs,
            "line-3",
            Duration::from_secs(60),
            Duration::from_secs(300),
        );
        assert!(
            early.contains("line-1"),
            "the stream was serving: {early:?}"
        );
        // The last line the holder had been served when its token was revoked.
        // The stream's buffer is 8 items, so a line this far past it was
        // printed by the workload after the revocation and not queued before.
        let served_at_revocation = highest_line(&early);
        d.revoke_out_of_band(CALLER);
        let target = served_at_revocation + AFTER_REVOCATION_LINES;
        // Wait on the observable state, not on a clock: either the stream
        // carries `target` (still being served), or it ends. The deadline
        // moves out while new bytes arrive and is only a generous bound.
        let hard = Instant::now() + Duration::from_secs(300);
        let mut idle_until = Instant::now() + Duration::from_secs(60);
        let mut tail = String::new();
        let mut ended = None;
        while Instant::now() < idle_until.min(hard) && highest_line(&tail) < target {
            match logs.next(Duration::from_millis(100)) {
                Next::Item(StreamItem::Item(ch)) => {
                    tail.push_str(&ch.text);
                    idle_until = Instant::now() + Duration::from_secs(60);
                }
                Next::Item(_) => {}
                Next::Idle => {}
                Next::End(e) => {
                    ended = Some(e);
                    break;
                }
            }
        }
        let late = highest_line(&tail) >= target;
        if defeat == "no-recheck" && !late && ended.is_none() {
            eprintln!(
                "defeated holder stopped being served: reached line {} of {target} \
                 (revoked at line {served_at_revocation}), load {}",
                highest_line(&tail),
                load_average()
            );
        }
        d.kill();
        (late, ended)
    };

    let (late, ended) = after_revocation("no-recheck");
    assert!(
        late,
        "defeated, the revoked holder must still be being served new output \
         (load {})",
        load_average()
    );
    assert_ne!(
        ended,
        Some(StreamEnd::Revoked),
        "defeated, nothing ends the stream"
    );

    let (late, ended) = after_revocation("none");
    assert_eq!(
        ended,
        Some(StreamEnd::Revoked),
        "undefeated, the stream ends as revoked"
    );
    assert!(
        !late,
        "undefeated, nothing printed after the revocation reaches the holder"
    );
}

/// Remove the scope and principal narrowing of the event feed. The stream then
/// tails the whole domain sequence and another principal's incarnation events
/// reach this caller. With the narrowing on it sees only its own scope.
#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_scope_narrowing_a_stream_shows_another_principal() {
    let foreign = |defeat: &str| -> bool {
        let f = Fixture::new(&format!("noscope-{defeat}"));
        let stranger = f.stranger("1");
        let d = f.daemon(&[
            ("FASTENV_WS_DEFEAT", defeat),
            ("FASTENV_WS_STRANGER_PID", &stranger.pid.to_string()),
        ]);
        let theirs = stranger.incarnation();
        let (_s, mine, _p) = run_service(&d, CALLER, SERVICE, 1, 2, 0);
        let c = d.client(CALLER);
        let (events, _) = c
            .event_stream(
                &scope_of(SERVICE),
                Cursor(0),
                StreamRequest {
                    buffer: 64,
                    deadline: Duration::from_secs(4),
                },
            )
            .expect("open the event stream");
        let (items, _) = drain_events(&events, Duration::from_secs(3));
        assert!(!items.is_empty(), "the stream served something");
        assert!(
            items.iter().any(|e| e.incarnation.as_ref() == Some(&mine)),
            "its own events are there either way"
        );
        let foreign = items
            .iter()
            .any(|e| e.incarnation.as_ref() == Some(&theirs));
        stranger.kill();
        d.kill();
        foreign
    };

    assert!(
        foreign("no-scope"),
        "defeated, another principal's incarnation events reach this caller"
    );
    assert!(
        !foreign("none"),
        "undefeated, a stream carries only its own scope"
    );
}

/// Let one cursor address either stream. A raw position presented to the
/// public log stream is then answered with whatever public bytes sit at that
/// number, which are not the bytes the holder of that cursor asked for. With
/// the two spaces disjoint it is refused by name.
#[cfg(debug_assertions)]
#[test]
fn defeat_run_with_one_shared_offset_space_replays_the_wrong_bytes() {
    let replay = |defeat: &str| -> (Value, Vec<Value>) {
        let f = Fixture::new(&format!("offsets-{defeat}"));
        let d = f.daemon(&[
            ("FASTENV_WS_DEFEAT", defeat),
            ("FASTENV_WS_SEGMENT", "1024"),
        ]);
        let c = d.client(CALLER);
        let (_s, inc, _pid) = run_service(&d, CALLER, SERVICE, 1, 20, 0);
        // Publish, so the public stream has bytes to be served by mistake.
        let (logs, _) = c
            .log_stream(
                &inc,
                LogCursor {
                    segment: 0,
                    offset: 0,
                },
                None,
                StreamRequest {
                    buffer: 32,
                    deadline: Duration::from_secs(10),
                },
            )
            .expect("open the log stream");
        let (text, _) = read_until(&logs, "line-15", Duration::from_secs(20));
        assert!(text.contains("line-1"), "there is public output to confuse");
        drop(logs);
        // Segment 1 is a raw segment number. No public segment is ever
        // numbered below `PUBLIC_SEGMENT_BASE`.
        let mut s = d.raw_stream(
            CALLER,
            json!({"protocol": 1, "query": "logs", "incarnation": inc,
                   "from": {"segment": 1, "offset": 0},
                   "stream": {"buffer": 8, "deadline_ms": 2000}}),
        );
        let reply = s.reply();
        let frames = if reply["ok"] == json!(true) {
            s.drain(64, Duration::from_secs(5))
        } else {
            vec![]
        };
        d.kill();
        (reply, frames)
    };

    let (reply, frames) = replay("shared-offsets");
    assert_eq!(
        reply["ok"],
        json!(true),
        "defeated, a raw position opens a public read: {reply}"
    );
    let served: String = frames
        .iter()
        .filter_map(|f| f["item"]["text"].as_str())
        .collect();
    assert!(
        served.contains("line-"),
        "defeated, the holder of a raw cursor is served the public bytes at that number: {frames:?}"
    );

    let (reply, _) = replay("none");
    assert!(
        refusal_of(&reply).contains("unknown-public-segment"),
        "undefeated, a raw position is refused by name: {reply}"
    );
}
