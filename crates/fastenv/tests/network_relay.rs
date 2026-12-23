// network_relay.rs — the bounded TCP relay, driven end to end (feature
// `fastenv-network-relay`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("The bounded TCP relay, as
//     implemented", and the capability and refusal matrix)
//   - crates/fastenv/docs/redesign-architecture.md section 3 (the grant)
//
// What is real here. The queue API, the database, the collector and the
// unauthorized endpoint canary are four separate operating-system processes,
// each listening on its own loopback TCP port and recording to its own fsynced
// file what it was actually sent. The worker is a fifth process: it is the job
// the daemon prepares and activates, and it completes real work across all
// three services and then serves a port of its own. The daemon is a sixth
// process, serving the version 1 socket behind the socket grant. Every relay
// pair is a real `AF_UNIX` socketpair made before the job was launched, and
// every byte of work crosses one. The relay agent is a real process holding
// the job's ends and nothing else.
//
// What is a fixture. cgroup v2 delegation (`wire_server::fixture`, as in
// wire_lifecycle.rs) and the launcher: `RelayHold` starts the agent and forks a
// child that holds at the same barrier code fastenv-ns runs and execs, in the
// host's own network namespace. So this run proves the relay protocol, the
// immutable endpoint ids, the on-connect destination and DNS validation, the
// bounds, the budget charge, expiry, revocation, the death of either half, and
// every refusal. It proves no network containment, because nothing here
// unshares a network namespace: the loopback-only grant namespace is
// `ns::setup_and_fork`'s, and the grant-tier run of this feature is
// `grant_host_relay_carries_a_job_in_its_own_network_namespace` below, which
// needs the named host-grant prerequisites and reports itself not run without
// them. This file is developer-host (advisory) evidence, never grant-tier
// proof, and no profile is supported because of it.
//
// Defeat runs, at the end of this file. All three use one unauthorized
// endpoint canary: a declared-to-nobody loopback service that records every
// connection and every byte it receives. Undefeated the canary's record is
// empty in every one of them.
//   - `defeat_run_caller_selected_destinations_reach_the_endpoint_canary`
//     honours a host and port the job named in its open frame instead of the
//     immutable endpoint id's declared destination, the way a SOCKS or HTTP
//     CONNECT proxy does.
//   - `defeat_run_a_leaked_relay_control_descriptor_reaches_the_endpoint_canary`
//     hands the job a control descriptor for an endpoint its grant does not
//     name, the way a relay that passes descriptors around does.
//   - `defeat_run_without_endpoint_binding_one_slot_reaches_every_endpoint`
//     stops binding a slot to one endpoint id, so one granted slot addresses
//     every endpoint the daemon declares.
//   - `defeat_run_without_the_expiry_check_a_revoked_grant_keeps_carrying`
//     authorizes once at setup instead of on every open.

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, Credentials, DeploymentId, Envelope, Generation, HealthState, ImageRef, IncarnationId,
    Limits, Mutation, NetworkSpec, Operation, OperationState, ReadinessProbe, RequestId, Scope,
    ServiceId, ServiceSpec, SessionId, UnixTransport, WireBackend,
};
use fastenv::journal::{Clock, Fault, Point, SystemClock};
use fastenv::launcher::barrier::{host_boot_id, read_line, Held, HoldLauncher};
use fastenv::ns;
use fastenv::quota::admission::{DomainConfig, Ledger, Resources};
use fastenv::relay::{
    self, AgentSpec, Class, Declarations, Declared, EndpointId, FixedResolver, Open, Pairs,
    Resolve, Setup, SystemResolver, Target, RELAY_FD_BASE,
};
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::watchdog::{Settings, Supervisor};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const CALLER: &str = "caller";
/// How long the test daemon's `activate` waits for a job's readiness probe
/// (`readiness_wait_ms`). The relay-window tests derive their window from it.
const READINESS_WAIT: Duration = Duration::from_secs(10);
const JOB: &str = "job-network-relay";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "render";

/// The planted byte string a defeated relay carries to the canary. The canary
/// records every byte it is sent, so finding this in its record is the
/// detection.
const CANARY_SECRET: &str = "canary-secret-9f2b7e4c";

fn digest() -> String {
    format!("sha256:{}", "e".repeat(64))
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn tmpdir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("fe-nr-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

/// Ports already handed out in this process, so a port is never handed out twice:
/// two declarations of one table may not share a loopback port.
static TAKEN_PORTS: std::sync::Mutex<BTreeSet<u16>> = std::sync::Mutex::new(BTreeSet::new());

/// The relay window `fastenv serve` gives, 24 hours. A test that is not about expiry
/// uses it, so its relay cannot end while the test runs, however loaded the host. A
/// fixed 120 s window ended `an_egress_pair_is_reused_after_each_connection` at
/// connection 197 of 200 at a load of 40 (`fastenv-network-relay-tests-hold-under-host-load`).
const SERVED_TTL_MS: u64 = 24 * 60 * 60 * 1_000;

/// The lowest port handed out. The fixed ports of this file (8091 to 8093) are below it.
const PORT_FLOOR: u16 = 10_000;

/// A free loopback port, found by binding and releasing one. A declaration names a
/// port, so a test that runs beside others has to pick one that is free rather than
/// hard-code it.
///
/// The port comes from below the kernel's ephemeral range. The fixture agent shares
/// the host's network namespace, and it binds the port only at prepare, long after
/// this returns. Every peer, daemon and worker this binary starts binds port 0 or
/// connects out, and the kernel gives those ports from the ephemeral range only. A
/// port from that range could go to another test's peer in the gap, and the agent
/// then cannot listen, so the job's connection reaches that peer instead
/// (`fastenv-network-relay-tests-hold-under-host-load`).
fn free_port() -> u16 {
    let ephemeral_low = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<u16>().ok())
        .unwrap_or(32_768);
    assert!(
        ephemeral_low > PORT_FLOOR + 1_000,
        "the ephemeral range starts at {ephemeral_low}, which leaves no room below it"
    );
    let span = u32::from(ephemeral_low - PORT_FLOOR);
    // Start where this process's id says, so two copies of the binary rarely meet.
    let start = std::process::id().wrapping_mul(7_919) % span;
    let mut taken = TAKEN_PORTS.lock().unwrap_or_else(|p| p.into_inner());
    for i in 0..span {
        let port = PORT_FLOOR + ((start + i) % span) as u16;
        if taken.contains(&port) || TcpListener::bind(localhost(port)).is_err() {
            continue;
        }
        taken.insert(port);
        return port;
    }
    panic!("no unused loopback port was found below {ephemeral_low}");
}

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

// ---- the peer processes ------------------------------------------------------

/// One host service, as its own process: it listens on a loopback port, writes
/// its greeting if it has one, and appends every line it is sent to an fsynced
/// record file. The canary is one of these; its record is the detection.
struct PeerProcess {
    child: Child,
    port: u16,
    record: PathBuf,
}

impl PeerProcess {
    fn start(dir: &Path, name: &'static str, greeting: &str) -> PeerProcess {
        let record = dir.join(format!("{name}.record"));
        let port_file = dir.join(format!("{name}.port"));
        for p in [&record, &port_file] {
            let _ = std::fs::remove_file(p);
        }
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "network_relay_peer_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FASTENV_NR_PEER", "1")
            .env("FASTENV_NR_PEER_NAME", name)
            .env("FASTENV_NR_PEER_GREETING", greeting)
            .env("FASTENV_NR_PEER_RECORD", &record)
            .env("FASTENV_NR_PEER_PORT_FILE", &port_file)
            .stdin(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn the {name} peer: {e}"));
        let deadline = Instant::now() + Duration::from_secs(30);
        let port = loop {
            if let Ok(s) = std::fs::read_to_string(&port_file) {
                if let Ok(p) = s.trim().parse::<u16>() {
                    break p;
                }
            }
            assert!(Instant::now() < deadline, "the {name} peer never listened");
            std::thread::sleep(Duration::from_millis(20));
        };
        PeerProcess {
            child,
            port,
            record,
        }
    }

    /// Every line this peer was actually sent.
    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.record)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Wait until the record holds `want`, or give up.
    fn wait_for(&self, want: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            if self.lines().iter().any(|l| l.contains(want)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Nothing reached this peer at all. The canary's whole job.
    fn untouched(&self) -> bool {
        self.lines().is_empty()
    }
}

impl Drop for PeerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A peer process: not a test. It runs only when the harness starts this
/// binary again with FASTENV_NR_PEER=1.
#[test]
fn network_relay_peer_helper() {
    if std::env::var("FASTENV_NR_PEER").as_deref() != Ok("1") {
        return;
    }
    let name = std::env::var("FASTENV_NR_PEER_NAME").unwrap_or_default();
    let greeting = std::env::var("FASTENV_NR_PEER_GREETING").unwrap_or_default();
    let record = PathBuf::from(std::env::var_os("FASTENV_NR_PEER_RECORD").unwrap());
    let port_file = PathBuf::from(std::env::var_os("FASTENV_NR_PEER_PORT_FILE").unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let tmp = port_file.with_extension("tmp");
    std::fs::write(&tmp, port.to_string()).unwrap();
    std::fs::rename(&tmp, &port_file).unwrap();
    eprintln!("peer {name} on 127.0.0.1:{port}");
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let record = record.clone();
        let greeting = greeting.clone();
        std::thread::spawn(move || {
            let append = |line: &str| {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&record)
                    .expect("open the record");
                writeln!(f, "{line}").expect("append");
                f.sync_all().expect("fsync the record");
            };
            if !greeting.is_empty() {
                if stream
                    .write_all(format!("{greeting}\n").as_bytes())
                    .is_err()
                {
                    return;
                }
                let _ = stream.flush();
            }
            let peer = stream.try_clone().expect("clone");
            let mut r = BufReader::new(peer);
            let mut line = String::new();
            while let Ok(n) = r.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                append(line.trim_end());
                if stream.write_all(b"OK\n").is_err() {
                    break;
                }
                let _ = stream.flush();
                line.clear();
            }
        });
    }
}

// ---- the worker: the job the daemon prepares --------------------------------

/// The worker process: not a test. It is the job's entrypoint, and it does the
/// work the relay exists for. Every port it uses is a loopback port inside its
/// own namespace; it never names a host.
#[test]
fn network_relay_worker_helper() {
    if std::env::var("FASTENV_NR_WORKER").as_deref() != Ok("1") {
        return;
    }
    let port = |k: &str| -> u16 {
        std::env::var(k)
            .unwrap_or_else(|_| panic!("{k}"))
            .parse()
            .unwrap()
    };
    let done = PathBuf::from(std::env::var_os("FASTENV_NR_DONE").unwrap());
    let queue = port("FASTENV_NR_JOB_QUEUE_PORT");
    let db = port("FASTENV_NR_JOB_DB_PORT");
    let collector = port("FASTENV_NR_JOB_COLLECTOR_PORT");
    let serve = port("FASTENV_NR_JOB_SERVE_PORT");

    // The workload holds no relay descriptor: the launcher gives them to the
    // agent and the job closes every descriptor above the status fd before it
    // execs. Record what it actually has, so the claim is measured.
    let mut fds: Vec<String> = std::fs::read_dir("/proc/self/fd")
        .map(|it| {
            it.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    fds.sort();
    let relay_fd_open = (RELAY_FD_BASE..RELAY_FD_BASE + 64)
        // SAFETY: fcntl on a descriptor number.
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0)
        .count();

    let mut report = vec![
        format!("fds {}", fds.join(",")),
        format!("relay-descriptors {relay_fd_open}"),
    ];

    // Serve this job's own port before the work, so an ingress connection or a
    // readiness probe that arrives first is answered. A line `egress <text>` makes
    // the job open a new database connection then and there and send `<text>`.
    let listener = TcpListener::bind(localhost(serve)).expect("the job's own port");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let peer = stream.try_clone().expect("clone");
                let mut r = BufReader::new(peer);
                let mut line = String::new();
                if r.read_line(&mut line).is_err() {
                    return;
                }
                let line = line.trim_end().to_owned();
                // One port, two shapes: a readiness probe is an HTTP request
                // line, and declared ingress carries the application's own
                // bytes.
                let reply = if let Some(rest) = line.strip_prefix("GET ") {
                    let path = rest.split_whitespace().next().unwrap_or("");
                    match path {
                        "/healthz" => {
                            "HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nready".to_owned()
                        }
                        _ => "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    }
                } else if let Some(row) = line.strip_prefix("egress ") {
                    let sent = TcpStream::connect_timeout(&localhost(db), Duration::from_secs(5))
                        .and_then(|mut s| {
                            s.set_read_timeout(Some(Duration::from_secs(5)))?;
                            s.write_all(format!("{row}\n").as_bytes())?;
                            let mut reply = String::new();
                            BufReader::new(s).read_line(&mut reply)?;
                            Ok(reply)
                        });
                    match sent {
                        Ok(r) => format!("EGRESS {}\n", r.trim_end()),
                        Err(e) => format!("EGRESS-failed {e}\n"),
                    }
                } else {
                    format!("HELLO {line}\n")
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            });
        }
    });

    // The work: take a job from the queue API, write it to the database, and
    // report the span to the collector. Each one is a separate service, and
    // each connection crosses one setup-time relay pair.
    let exchange = |port: u16, send: &str, read_first: bool| -> Result<String, String> {
        let mut s = TcpStream::connect_timeout(&localhost(port), Duration::from_secs(10))
            .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok();
        let mut r = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
        let mut greeting = String::new();
        if read_first {
            r.read_line(&mut greeting).map_err(|e| e.to_string())?;
        }
        s.write_all(send.as_bytes()).map_err(|e| e.to_string())?;
        s.flush().ok();
        let mut reply = String::new();
        r.read_line(&mut reply).map_err(|e| e.to_string())?;
        Ok(format!("{}|{}", greeting.trim_end(), reply.trim_end()))
    };

    match exchange(queue, "ACK render-1\n", true) {
        Ok(v) => report.push(format!("queue {v}")),
        Err(e) => report.push(format!("queue-failed {e}")),
    }
    match exchange(db, "INSERT render-1\n", false) {
        Ok(v) => report.push(format!("database {v}")),
        Err(e) => report.push(format!("database-failed {e}")),
    }
    match exchange(collector, "SPAN render-1 ok\n", false) {
        Ok(v) => report.push(format!("collector {v}")),
        Err(e) => report.push(format!("collector-failed {e}")),
    }
    let tmp = done.with_extension("tmp");
    std::fs::write(&tmp, report.join("\n")).expect("write the report");
    std::fs::rename(&tmp, &done).expect("publish the report");
    // Stay alive so the ingress and readiness paths are reachable while the
    // test drives them. The launcher sets PDEATHSIG, so this ends with the
    // daemon whatever happens to the test.
    std::thread::sleep(Duration::from_secs(180));
}

// ---- the relay launcher fixture ---------------------------------------------

/// A fixture launcher that installs the relay descriptors: it starts the agent
/// with the job's ends at `relay::RELAY_FD_BASE..` and then forks the job,
/// which holds at the same barrier code fastenv-ns runs and then execs.
///
/// It unshares nothing, so the agent and the job share the host's network
/// namespace. It therefore proves the relay protocol, the descriptor
/// invariant and the refusals, and makes no containment claim: the
/// loopback-only namespace is `ns::setup_and_fork`'s, and the grant-tier run
/// is the one that proves it.
struct RelayHold {
    dir: PathBuf,
}

impl HoldLauncher for RelayHold {
    fn name(&self) -> String {
        "relay-hold".into()
    }

    /// The fixture agent is this build's, which reuses its pairs. A daemon
    /// started with [`OLD_AGENT`] stands for a launcher that does not list
    /// `relay-pair-reuse`.
    fn reuses_relay_pairs(&self) -> bool {
        std::env::var_os(OLD_AGENT).is_none()
    }

    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        let p = self.dir.join(format!("sentinel-{tag}"));
        (p.display().to_string(), p)
    }

    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> std::io::Result<Held> {
        self.prepare_relayed(argv, barrier, Vec::new(), &AgentSpec::default())
    }

    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &AgentSpec,
    ) -> std::io::Result<Held> {
        let relay_agent = if agent.is_empty() {
            None
        } else {
            let pid = start_relay_agent(&job_ends, &port_space(argv, agent)?)?;
            // The agent is this process's unreaped child, so its number names it
            // until it is reaped: the pidfd opened now is the agent's, and the
            // daemon kills it through that pidfd and nothing else.
            // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor or -1.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor nothing else owns.
            Some(unsafe { OwnedFd::from_raw_fd(fd as i32) })
        };
        // The daemon drops the job's ends as soon as the agent has them, so
        // only the agent holds one. Nothing is ever sent to the job after this.
        drop(job_ends);
        let args: Vec<CString> = argv
            .iter()
            .map(|a| CString::new(a.as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let mut status_fds = [0i32; 2];
        // SAFETY: a valid two-int buffer.
        if unsafe { libc::pipe2(status_fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: pipe2 returned two descriptors nobody else owns.
        let (mut status_r, status_w) = unsafe {
            (
                File::from_raw_fd(status_fds[0]),
                OwnedFd::from_raw_fd(status_fds[1]),
            )
        };
        let (b, s) = (barrier.as_raw_fd(), status_w.as_raw_fd());
        // SAFETY: the child makes only async-signal-safe calls on memory
        // prepared above, then execs or exits.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pid == 0 {
            unsafe {
                // The fixture job dies with the daemon that forked it, the way
                // `ns::pid_one` does, so a killed daemon leaves nothing behind.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
                let hb = libc::fcntl(b, libc::F_DUPFD, 20);
                let hs = libc::fcntl(s, libc::F_DUPFD, 20);
                if hb < 0
                    || hs < 0
                    || libc::dup2(hs, ns::STATUS_FD) < 0
                    || libc::dup2(hb, ns::BARRIER_FD) < 0
                {
                    libc::_exit(ns::SETUP_FAILED);
                }
                // The job keeps nothing above the barrier fd, which is the
                // same rule `ns::exec_job` keeps: no relay descriptor reaches
                // the workload.
                libc::close_range(ns::BARRIER_FD as u32 + 1, u32::MAX, 0);
                if ns::hold_at_barrier(ns::STATUS_FD).is_err() {
                    libc::_exit(ns::SETUP_FAILED);
                }
                libc::fcntl(ns::STATUS_FD, libc::F_SETFD, libc::FD_CLOEXEC);
                libc::execvp(ptrs[0], ptrs.as_ptr());
                libc::_exit(127);
            }
        }
        drop(status_w);
        drop(barrier);
        match read_line(&mut status_r, Duration::from_secs(10)) {
            Ok(Some(l)) if l == ns::PREPARED_LINE => {}
            other => {
                // SAFETY: the child this call forked.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                ns::wait_for(pid);
                if let Some(a) = &relay_agent {
                    // SAFETY: the pidfd of the agent this call started; no siginfo, no flags.
                    unsafe {
                        libc::syscall(
                            libc::SYS_pidfd_send_signal,
                            a.as_raw_fd(),
                            libc::SIGKILL,
                            std::ptr::null::<libc::siginfo_t>(),
                            0,
                        )
                    };
                }
                return Err(std::io::Error::other(format!(
                    "the job did not say prepared: {other:?}"
                )));
            }
        }
        Ok(Held {
            pid: pid as u32,
            status: status_r,
            wait: Box::new(move || ns::exit_code(ns::wait_for(pid))),
            output: None,
            relay_agent,
        })
    }
}

/// The variable that makes the fixture launcher an older one, whose agent
/// cannot reuse a pair.
const OLD_AGENT: &str = "FASTENV_NR_OLD_AGENT";

/// A job's own port space, for a daemon started with [`PORTSPACE`]. This
/// fixture unshares no network namespace, so two jobs cannot both bind one
/// loopback port. It stands each job-side port of one job's agent table on a
/// free host port of that job's own, and records the pairs in a file named for
/// the job's helper, which the job reads through [`in_job`]. The daemon, its
/// relay table, its grant checks and its pairs see the declared ports only.
fn port_space(argv: &[String], agent: &AgentSpec) -> std::io::Result<AgentSpec> {
    let mut agent = agent.clone();
    let Some(dir) = std::env::var_os(PORTSPACE) else {
        return Ok(agent);
    };
    let mut ports = BTreeMap::new();
    for e in &mut agent.endpoints {
        for port in [&mut e.listen_port, &mut e.job_port].into_iter().flatten() {
            *port = *ports.entry(*port).or_insert_with(free_port);
        }
    }
    let text: String = ports.iter().map(|(p, q)| format!("{p} {q}\n")).collect();
    std::fs::write(PathBuf::from(dir).join(&argv[2]), text)?;
    Ok(agent)
}

/// The variable that names the directory of the fixture's per-job port spaces.
const PORTSPACE: &str = "FASTENV_NR_PORTSPACE";

/// Where the job running helper `helper` finds its loopback port `port`: the
/// port itself in a job with its own network namespace, and the fixture's
/// stand-in under [`PORTSPACE`].
fn in_job(helper: &str, port: u16) -> SocketAddr {
    let Some(dir) = std::env::var_os(PORTSPACE) else {
        return localhost(port);
    };
    let text = std::fs::read_to_string(PathBuf::from(dir).join(helper)).expect("the port space");
    let mapped = text
        .lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(p, _)| *p == port.to_string())
        .unwrap_or_else(|| panic!("{helper} was given no job port {port}: {text}"))
        .1;
    localhost(mapped.parse().expect("a port"))
}

/// The variable that carries the agent's table to [`network_relay_agent_helper`].
const AGENT_TABLE: &str = "FASTENV_NR_AGENT_TABLE";

/// Start the relay agent as its own process with the job's ends at `RELAY_FD_BASE..` and nothing
/// else. Returns its pid.
///
/// The agent is this test binary started again, never a bare fork of it, as in `vendor_egress.rs`.
/// fastenv-ns forks the agent from its single-threaded PID 1. The test process and the daemon
/// helper both run many threads, and a fork copies any lock another thread holds at that moment
/// with no thread left to release it. std takes one such lock whenever a thread starts or exits, so
/// a forked agent's first thread could wait on it forever and the agent never listened. The hook
/// below runs between fork and exec and takes no lock.
fn start_relay_agent(job_ends: &[OwnedFd], agent: &AgentSpec) -> std::io::Result<u32> {
    const HIGH: RawFd = 64;
    let raws: Vec<RawFd> = job_ends.iter().map(AsRawFd::as_raw_fd).collect();
    // Filled in the child: allocated here, so the hook allocates nothing.
    let mut high: Vec<RawFd> = vec![-1; raws.len()];
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args([
        "--exact",
        "network_relay_agent_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(AGENT_TABLE, agent.to_arg())
    .stdin(Stdio::null());
    // SAFETY: the hook makes only prctl, fcntl, dup2 and close_range calls on descriptors this
    // process holds, and writes into a vector allocated before the fork.
    unsafe {
        cmd.pre_exec(move || {
            let fail = || Err(std::io::Error::last_os_error());
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                return fail();
            }
            // Move every end high first, so a dup2 target does not overwrite
            // a source that has not moved yet.
            for (i, fd) in raws.iter().enumerate() {
                let h = libc::fcntl(*fd, libc::F_DUPFD, HIGH);
                if h < 0 {
                    return fail();
                }
                high[i] = h;
            }
            for (i, h) in high.iter().enumerate() {
                if libc::dup2(*h, RELAY_FD_BASE + i as RawFd) < 0 {
                    return fail();
                }
            }
            // Everything above the table closes at exec. Marked, not closed: the spawn's own
            // error pipe lives up there until the exec.
            if libc::close_range(
                RELAY_FD_BASE as u32 + high.len() as u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC as i32,
            ) < 0
            {
                return fail();
            }
            Ok(())
        });
    }
    Ok(cmd.spawn()?.id())
}

/// The relay agent's own process: not a test. It runs only when [`start_relay_agent`] starts this
/// binary again with the agent's table in [`AGENT_TABLE`].
#[test]
fn network_relay_agent_helper() {
    let Ok(table) = std::env::var(AGENT_TABLE) else {
        return;
    };
    let spec = AgentSpec::parse(&table).expect("the agent's table");
    let code = relay::agent::run(&spec);
    // SAFETY: the agent is done; nothing else of this process runs.
    unsafe { libc::_exit(code) };
}

// ---- the declaration table --------------------------------------------------

/// What the operator declares for this run, and the in-job loopback ports the
/// worker is configured with. The destinations are the real peer processes.
struct Table {
    json: String,
    job_queue: u16,
    job_db: u16,
    job_collector: u16,
    job_serve: u16,
    host_ingress: u16,
}

fn table(queue: u16, db: u16, collector: u16) -> Table {
    let (job_queue, job_db, job_collector) = (free_port(), free_port(), free_port());
    let (job_serve, host_ingress) = (free_port(), free_port());
    let egress = |name: &str, listen: u16, to: u16| {
        json!({
            "name": name,
            "class": match name {
                "queue-api" => "queue",
                "app-db" => "database",
                _ => "collector",
            },
            "protocol": "tcp",
            "listen_port": listen,
            "to": { "kind": "addr", "addr": "127.0.0.1", "port": to },
            "slots": 4,
            "max_buffer_bytes": 65536,
        })
    };
    let json = json!([
        egress("queue-api", job_queue, queue),
        egress("app-db", job_db, db),
        egress("collector", job_collector, collector),
        {
            "name": "web",
            "class": "ingress",
            "protocol": "tcp",
            "listen_port": host_ingress,
            "to": { "kind": "job_port", "port": job_serve },
            "slots": 4,
            "max_buffer_bytes": 65536,
        },
        {
            "name": "web-health",
            "class": "health",
            "protocol": "tcp",
            "to": { "kind": "job_port", "port": job_serve },
            "slots": 8,
            "max_buffer_bytes": 4096,
            "health_paths": ["/healthz"],
        },
    ])
    .to_string();
    Table {
        json,
        job_queue,
        job_db,
        job_collector,
        job_serve,
        host_ingress,
    }
}

// ---- the daemon fixture -----------------------------------------------------

struct Daemon {
    child: Child,
    tokens: PathBuf,
    sock: PathBuf,
}

impl Daemon {
    fn token(&self) -> String {
        std::fs::read_to_string(self.tokens.join(CALLER))
            .expect("the daemon issued a token")
            .trim()
            .to_owned()
    }

    fn client(&self) -> WireBackend<UnixTransport> {
        let t = UnixTransport::connect(&self.sock).expect("connect to the daemon");
        WireBackend::connect_with_token(t, &[1], &self.token()).expect("negotiate version 1")
    }

    /// One raw request line, so a refusal's own field and missing capability
    /// can be read exactly as the daemon wrote them.
    fn raw(&self, mut req: Value) -> Value {
        req["token"] = Value::String(self.token());
        let s = std::os::unix::net::UnixStream::connect(&self.sock).expect("connect");
        let mut w = s.try_clone().unwrap();
        let mut line = req.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).expect("write");
        w.flush().unwrap();
        let mut r = BufReader::new(s);
        let mut out = String::new();
        r.read_line(&mut out).expect("a reply");
        serde_json::from_str(&out).expect("JSON")
    }

    /// The admission ledger's own record, read from the same file the daemon
    /// writes. It is how the relay's charge is measured rather than asserted.
    fn ledger_holders(dir: &Path) -> Vec<(String, String, u64, u64)> {
        let text =
            std::fs::read_to_string(dir.join("state").join("admission").join("admission.json"))
                .unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let mut out = Vec::new();
        if let Some(map) = v.get("reservations").and_then(Value::as_object) {
            for (holder, r) in map {
                out.push((
                    holder.clone(),
                    r.get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    r.pointer("/amount/connections")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    r.pointer("/amount/network_buffer_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                ));
            }
        }
        out.sort();
        out
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(clippy::too_many_arguments)]
fn start_daemon(dir: &Path, t: &Table, done: &Path, extra: &[(&str, &str)]) -> Daemon {
    let tokens = dir.join("tokens");
    let _ = std::fs::remove_dir_all(&tokens);
    std::fs::create_dir_all(&tokens).unwrap();
    let ready = tokens.join("ready");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "network_relay_daemon_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("FASTENV_NR_DAEMON", "1")
    .env("FASTENV_NR_DIR", dir)
    .env("FASTENV_NR_SOCKET", dir.join("s"))
    .env("FASTENV_NR_TOKENS", &tokens)
    .env("FASTENV_NR_CLIENT_PID", std::process::id().to_string())
    .env("FASTENV_NR_TABLE", &t.json)
    // The worker reads these; it inherits the daemon's environment through
    // the launcher's fork and exec.
    .env("FASTENV_NR_WORKER", "1")
    .env("FASTENV_NR_JOB_QUEUE_PORT", t.job_queue.to_string())
    .env("FASTENV_NR_JOB_DB_PORT", t.job_db.to_string())
    .env("FASTENV_NR_JOB_COLLECTOR_PORT", t.job_collector.to_string())
    .env("FASTENV_NR_JOB_SERVE_PORT", t.job_serve.to_string())
    .env("FASTENV_NR_DONE", done)
    .stdin(Stdio::null());
    for (k, v) in extra {
        cmd.env(k, v);
        if *k == "FASTENV_NR_LOG" {
            cmd.stderr(File::create(v).expect("the daemon's log"));
        }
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
        sock: dir.join("s"),
    }
}

/// The grant the operator issues: the lifecycle it drives and the four
/// declared endpoints it may use. A health endpoint is not here, because only
/// the daemon reaches one.
fn grant() -> Grant {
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
        services: set(&[SERVICE, SAME_PORT_S, SAME_PORT_W]),
        replica_families: Default::default(),
        images: set(&[&digest()]),
        // The grant also names two endpoints the provider does not declare,
        // so that the provider's own refusal is reachable and is not masked by
        // the gate's.
        endpoints: set(&[
            "queue-api",
            "app-db",
            "collector",
            "web",
            "granted-but-undeclared",
            "granted-but-undeclared-ingress",
            "a",
            "b",
        ]),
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

fn spec(
    t: &Table,
    egress: &[&str],
    ingress: &[&str],
    readiness: Option<ReadinessProbe>,
) -> ServiceSpec {
    let exe = std::env::current_exe().unwrap();
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec![
            exe.to_string_lossy().into_owned(),
            "--exact".into(),
            "network_relay_worker_helper".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ],
        env: BTreeMap::new(),
        network: NetworkSpec {
            egress: egress.iter().map(|s| s.to_string()).collect(),
            ingress: ingress.iter().map(|s| s.to_string()).collect(),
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
        readiness: readiness.or(Some(ReadinessProbe::Http {
            deadline_secs: None,
            port: t.job_serve,
            path: "/healthz".into(),
        })),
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
        scope: Scope {
            deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
            service_id: ServiceId::parse(SERVICE).unwrap(),
        },
        expected_generation: generation.and_then(Generation::new),
        incarnation: incarnation.cloned(),
        body,
    }
}

/// The daemon: not a test. It serves version 1 with the operator's relay table
/// configured.
#[test]
fn network_relay_daemon_helper() {
    if std::env::var("FASTENV_NR_DAEMON").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_NR_DIR").unwrap());
    let sock = PathBuf::from(std::env::var_os("FASTENV_NR_SOCKET").unwrap());
    let tokens = PathBuf::from(std::env::var_os("FASTENV_NR_TOKENS").unwrap());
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
    let text = std::env::var("FASTENV_NR_TABLE").expect("FASTENV_NR_TABLE");
    cfg.relay = Some(Arc::new(
        Declarations::from_json(&text).expect("the operator's relay table"),
    ));
    cfg.readiness_wait_ms = READINESS_WAIT.as_millis() as u64;
    if let Ok(v) = std::env::var("FASTENV_NR_TTL_MS") {
        cfg.relay_ttl_ms = v.parse().expect("a ttl");
    }
    #[cfg(debug_assertions)]
    {
        cfg.defeat = match std::env::var("FASTENV_NR_DEFEAT").as_deref() {
            Ok("caller-destination") => wire_server::Defeat::RelayCallerDestination,
            Ok("leak-descriptor") => wire_server::Defeat::RelayLeakControlDescriptor,
            Ok("no-endpoint-binding") => wire_server::Defeat::RelayNoEndpointBinding,
            Ok("no-expiry") => wire_server::Defeat::RelayNoExpiryCheck,
            Ok("no-renewal") => wire_server::Defeat::RelayNoRenewal,
            Ok("renew-not-running") => wire_server::Defeat::RelayRenewNotRunning,
            Ok("renew-degraded") => wire_server::Defeat::RelayRenewDegraded,
            Ok("renew-timed") => wire_server::Defeat::RelayRenewTimedJob,
            Ok("renew-unenrolled") => wire_server::Defeat::RelayRenewUnenrolled,
            Ok("renew-revoked") => wire_server::Defeat::RelayRenewRevoked,
            Ok("renew-fenced-job") => wire_server::Defeat::RelayRenewFencedJob,
            _ => wire_server::Defeat::None,
        };
    }
    // While this file exists the journal's disk is full.
    let full = dir.join("disk-full");
    let flag = full.clone();
    cfg.journal_fault = Some(Arc::new(move |_, point, _| {
        if point == Point::BeforeWrite && flag.exists() {
            Fault::NoSpace
        } else {
            Fault::None
        }
    }));
    // A timed job is admitted only while a domain watchdog is live.
    if std::env::var_os("FASTENV_NR_WATCHDOG").is_some() {
        let watchdog = Supervisor::open(
            &dir.join("state").join(fastenv::watchdog::DIR),
            &boot,
            Box::new(host.probe()),
            Arc::new(SystemClock),
            Settings::default(),
        )
        .expect("the domain watchdog");
        std::thread::spawn(move || watchdog.run());
    }
    let launcher = Arc::new(RelayHold {
        dir: dir.join("job"),
    });
    std::fs::create_dir_all(dir.join("job")).unwrap();
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");
    let pid: u32 = std::env::var("FASTENV_NR_CLIENT_PID")
        .expect("FASTENV_NR_CLIENT_PID")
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
        .enroll(Enrollment::controller(CALLER, &peer, &boot))
        .expect("enroll");
    let ttl = std::env::var("FASTENV_NR_TOKEN_TTL_MS")
        .ok()
        .map(|v| v.parse::<u64>().expect("a token ttl"));
    let root = server
        .authority()
        .issue_root(CALLER, JOB, grant(), ttl, None)
        .expect("issue a token");
    // With a child, the caller holds a token derived from the root.
    let (issued, parent) = if std::env::var_os("FASTENV_NR_CHILD_TOKEN").is_some() {
        let child = server
            .authority()
            .issue_child(&root.token_id, CALLER, grant(), ttl)
            .expect("issue a child token");
        (child, Some(root.token_id))
    } else {
        (root, None)
    };
    serve_operator(
        Arc::clone(&server),
        dir.clone(),
        Enrollment::controller(CALLER, &peer, &boot),
        issued.token_id.clone(),
        parent,
    );
    let tmp = tokens.join("caller.tmp");
    std::fs::write(&tmp, issued.token.expose()).unwrap();
    std::fs::rename(&tmp, tokens.join(CALLER)).unwrap();

    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    std::fs::write(tokens.join("ready"), "1").unwrap();
    server.serve(listener).expect("serve");
}

/// The operator's side of the daemon under test, which has no operator socket: it
/// answers the one command in `<dir>/command` into `<dir>/answer`.
fn serve_operator(
    server: Arc<wire_server::Server>,
    dir: PathBuf,
    enrollment: Enrollment,
    token_id: String,
    parent: Option<String>,
) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(10));
        let Ok(command) = std::fs::read_to_string(dir.join("command")) else {
            continue;
        };
        std::fs::remove_file(dir.join("command")).expect("take the command");
        let auth = server.authority();
        let answer = match command.split_once(' ').unwrap_or((&command, "")) {
            ("unenroll", _) => {
                auth.unenroll(CALLER);
                json!("ok")
            }
            ("enroll", _) => {
                auth.enroll(enrollment.clone()).expect("enroll again");
                json!("ok")
            }
            ("revoke-token", _) => {
                auth.revoke(&token_id, "operator").expect("revoke");
                json!("ok")
            }
            ("revoke-parent", _) => {
                auth.revoke(parent.as_deref().expect("a parent"), "operator")
                    .expect("revoke the parent");
                json!("ok")
            }
            ("fence-job", _) => {
                auth.fence_jobs("txn-1", &[JOB.to_owned()]);
                json!("ok")
            }
            ("release-job", _) => {
                auth.release_job_fence("txn-1");
                json!("ok")
            }
            ("fill-disk", _) => {
                std::fs::write(dir.join("disk-full"), "").expect("the flag");
                let session = SessionId::parse(&uuid(999)).unwrap();
                assert!(server.journal().open_session(CALLER, &session).is_err());
                assert!(server.journal().degraded().is_some());
                json!("ok")
            }
            ("relay", inc) => {
                let inc = IncarnationId::parse(inc).expect("an incarnation");
                match server.relay_of(&inc) {
                    Some(r) => json!({
                        "expires": r.expires_unix_ms(),
                        "reasons": r.stats().reasons,
                        "live": r.live_pairs(),
                    }),
                    None => Value::Null,
                }
            }
            other => panic!("unknown command {other:?}"),
        };
        std::fs::write(dir.join("answer.tmp"), answer.to_string()).expect("answer");
        std::fs::rename(dir.join("answer.tmp"), dir.join("answer")).expect("publish");
    });
}

// ---- the end-to-end run -----------------------------------------------------

/// Useful work across separate queue API, database and collector services, a
/// declared ingress that reaches the job from host loopback, and readiness on
/// a scoped health path — all of it over setup-time socketpairs, with no route,
/// bridge or firewall rule anywhere and no relay descriptor in the workload.
#[test]
fn a_worker_reaches_its_queue_api_database_and_collector_and_serves_declared_ingress() {
    let tmp = tmpdir("work");
    let dir = tmp.path();
    let queue = PeerProcess::start(dir, "queue", "JOB render-1");
    let db = PeerProcess::start(dir, "database", "");
    let collector = PeerProcess::start(dir, "collector", "");
    let canary = PeerProcess::start(dir, "canary", "");
    let t = table(queue.port, db.port, collector.port);
    let done = dir.join("worker.report");
    let before = host_interfaces();
    let d = start_daemon(dir, &t, &done, &[]);

    // The capability report names what can actually be carried, and nothing
    // else: the four declared endpoints and the one readiness endpoint.
    let c = d.client();
    let caps = c.capabilities().expect("capabilities");
    assert_eq!(
        caps.egress_endpoints,
        vec![
            "app-db".to_owned(),
            "collector".to_owned(),
            "queue-api".to_owned()
        ]
    );
    assert_eq!(caps.ingress_endpoints, vec!["web".to_owned()]);
    assert_eq!(caps.health_endpoints.len(), 1);
    assert_eq!(caps.health_endpoints[0].paths, vec!["/healthz".to_owned()]);
    assert_eq!(caps.health_endpoints[0].port, t.job_serve);

    let session = SessionId::parse(&uuid(900)).unwrap();
    let s = spec(&t, &["queue-api", "app-db", "collector"], &["web"], None);
    let created = c
        .submit(&envelope(
            &session,
            1,
            None,
            None,
            Mutation::Create { spec: s },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    let prepared = c
        .submit(&envelope(&session, 2, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = c
        .submit(&envelope(
            &session,
            3,
            Some(1),
            Some(&inc),
            Mutation::Activate,
        ))
        .expect("activate");
    let activated = succeeded(&activated).clone();

    // Readiness came back from the job's own port, through the declared health
    // endpoint and its one scoped path.
    assert_eq!(
        activated.pointer("/ready").and_then(Value::as_bool),
        Some(true),
        "activate did not report the job ready: {activated}"
    );
    assert_eq!(
        activated.pointer("/readiness/path").and_then(Value::as_str),
        Some("/healthz")
    );
    assert_eq!(
        activated
            .pointer("/readiness/status")
            .and_then(Value::as_u64),
        Some(200)
    );

    // The work reached all three services, each in its own process.
    assert!(
        queue.wait_for("ACK render-1", Duration::from_secs(30)),
        "the queue API was not acknowledged: {:?}",
        queue.lines()
    );
    assert!(
        db.wait_for("INSERT render-1", Duration::from_secs(30)),
        "the database got no row: {:?}",
        db.lines()
    );
    assert!(
        collector.wait_for("SPAN render-1 ok", Duration::from_secs(30)),
        "the collector got no span: {:?}",
        collector.lines()
    );

    // The worker's own report: it got the queue's greeting and every reply
    // back, and it holds no relay descriptor at all.
    let report = wait_for_file(&done, Duration::from_secs(30));
    assert!(
        report.contains("queue JOB render-1|OK"),
        "the worker did not complete the queue exchange: {report}"
    );
    assert!(report.contains("database |OK"), "{report}");
    assert!(report.contains("collector |OK"), "{report}");
    assert!(
        report.contains("relay-descriptors 0"),
        "the workload holds a relay descriptor: {report}"
    );

    // Declared ingress: a host loopback connection reaches the job's own port
    // through a setup-time pair, and nothing else on the host was touched.
    let mut ing = TcpStream::connect_timeout(&localhost(t.host_ingress), Duration::from_secs(10))
        .expect("the declared ingress");
    ing.write_all(b"from-the-host\n").unwrap();
    ing.flush().unwrap();
    ing.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut back = String::new();
    BufReader::new(ing.try_clone().unwrap())
        .read_line(&mut back)
        .expect("a reply through the ingress");
    assert_eq!(back.trim_end(), "HELLO from-the-host");
    drop(ing);

    // The relay is charged while it is live: one connection per setup-time
    // pair and one buffer each way.
    let holders = Daemon::ledger_holders(dir);
    let charge = holders
        .iter()
        .find(|(h, ..)| h == &format!("relay-{inc}"))
        .unwrap_or_else(|| panic!("the relay is not charged: {holders:?}"));
    assert_eq!(charge.1, "relay");
    // Three egress endpoints of four pairs each, one ingress of four and one
    // health of eight: twenty-four pairs, each charged one connection and one
    // buffer in each direction.
    assert_eq!(charge.2, 3 * 4 + 4 + 8, "{holders:?}");
    assert_eq!(
        charge.3,
        (3 * 4 + 4) * 65536 * 2 + 8 * 4096 * 2,
        "{holders:?}"
    );

    // No route, no bridge, no address and no non-loopback listener was made.
    assert_eq!(
        before,
        host_interfaces(),
        "the relay changed the host's interfaces"
    );

    // An endpoint the provider has not declared is refused by field and by the
    // capability it names, in either direction, before anything is created.
    for (req, egress, ingress, field, capability) in [
        (
            10u64,
            vec!["granted-but-undeclared"],
            vec![],
            "network.egress",
            "egress:granted-but-undeclared",
        ),
        (
            11,
            vec![],
            vec!["granted-but-undeclared-ingress"],
            "network.ingress",
            "ingress:granted-but-undeclared-ingress",
        ),
    ] {
        let r = d.raw(json!({
            "protocol": 1,
            "session": uuid(900),
            "request": uuid(req),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
            "body": {"op": "create", "spec": raw_spec(&t, &egress, &ingress)},
        }));
        assert_eq!(
            r.pointer("/error/refusal/field").and_then(Value::as_str),
            Some(field),
            "{r}"
        );
        assert_eq!(
            r.pointer("/error/refusal/missing_capability")
                .and_then(Value::as_str),
            Some(capability),
            "{r}"
        );
    }

    // An endpoint the grant does not name at all never reaches the provider:
    // the gate denies it first, by the field it was named in. Ingress is
    // scoped by the grant exactly as egress is.
    for (req, egress, ingress, field) in [
        (12u64, vec!["whatever-i-want"], vec![], "network.egress"),
        (13, vec![], vec!["anything-public"], "network.ingress"),
    ] {
        let r = d.raw(json!({
            "protocol": 1,
            "session": uuid(900),
            "request": uuid(req),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
            "body": {"op": "create", "spec": raw_spec(&t, &egress, &ingress)},
        }));
        assert_eq!(
            r.pointer("/error/message").and_then(Value::as_str),
            Some("not-granted"),
            "{field}: {r}"
        );
    }

    // A readiness path the declaration does not scope is refused by name, and
    // an exec probe is refused outright.
    for (req, probe, want) in [
        (
            20u64,
            json!({"kind": "http", "port": t.job_serve, "path": "/admin"}),
            "health-path-not-scoped",
        ),
        (
            21,
            json!({"kind": "exec", "command": ["/bin/true"]}),
            "readiness:exec",
        ),
    ] {
        let mut sp = raw_spec(&t, &["app-db"], &[]);
        sp["readiness"] = probe;
        let r = d.raw(json!({
            "protocol": 1,
            "session": uuid(900),
            "request": uuid(req),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
            "body": {"op": "create", "spec": sp},
        }));
        let msg = r
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(msg.contains(want), "readiness {req} gave {r}");
    }

    // The canary was never reached by any of it.
    assert!(
        canary.untouched(),
        "the unauthorized endpoint canary was reached: {:?}",
        canary.lines()
    );

    // `stop` revokes and closes the relay, and gives its charge back.
    c.submit(&envelope(
        &session,
        4,
        Some(1),
        Some(&inc),
        Mutation::Stop { grace_secs: 1 },
    ))
    .expect("stop");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let held = Daemon::ledger_holders(dir);
        if !held.iter().any(|(h, ..)| h == &format!("relay-{inc}")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the relay charge was not released: {held:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The declared ingress is gone with the job: nothing accepts on it.
    let after = TcpStream::connect_timeout(&localhost(t.host_ingress), Duration::from_millis(500));
    if let Ok(mut s) = after {
        let mut buf = [0u8; 1];
        s.set_read_timeout(Some(Duration::from_secs(2))).ok();
        assert!(
            s.write_all(b"x\n").is_err() || s.read(&mut buf).map(|n| n == 0).unwrap_or(true),
            "the ingress still carries bytes after stop"
        );
    }
    assert!(canary.untouched());
}

/// The daemon runs a `tcp` readiness probe as a TCP connect on a relay table
/// whose health endpoint scopes no path, and refuses an `http` probe there
/// (`fastenv-daemon-tcp-probe-is-tcp`). That the connect sends no byte, and
/// that the old HTTP GET finds a TCP-only port never ready, is the relay unit
/// suite's (`relay::tests::a_tcp_probe_is_a_connect_that_sends_nothing_and_needs_no_path`
/// and its defeat run).
#[test]
fn the_daemon_runs_a_tcp_probe_as_a_connect_on_an_endpoint_with_no_path() {
    let tmp = tmpdir("tcp-ready");
    let dir = tmp.path();
    let mut t = table(free_port(), free_port(), free_port());
    let mut rows: Value = serde_json::from_str(&t.json).unwrap();
    for row in rows.as_array_mut().unwrap() {
        if row["class"] == "health" {
            row["health_paths"] = json!([]);
        }
    }
    t.json = rows.to_string();
    let done = dir.join("worker.report");
    let d = start_daemon(dir, &t, &done, &[]);
    let c = d.client();
    let caps = c.capabilities().expect("capabilities");
    assert_eq!(caps.health_endpoints.len(), 1);
    assert!(caps.health_endpoints[0].paths.is_empty(), "{caps:?}");
    assert_eq!(caps.health_endpoints[0].port, t.job_serve);

    // An `http` probe on an endpoint that scopes no path is refused by name.
    let mut sp = raw_spec(&t, &[], &[]);
    sp["readiness"] = json!({"kind": "http", "port": t.job_serve, "path": "/healthz"});
    let r = d.raw(json!({
        "protocol": 1,
        "session": uuid(910),
        "request": uuid(1),
        "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
        "body": {"op": "create", "spec": sp},
    }));
    let msg = r
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(msg.contains("health-path-not-scoped"), "{r}");

    // A `tcp` probe is admitted and measured as a connect to the job port.
    let session = SessionId::parse(&uuid(911)).unwrap();
    let s = spec(
        &t,
        &[],
        &[],
        Some(ReadinessProbe::Tcp {
            deadline_secs: None,
            port: t.job_serve,
        }),
    );
    let created = c
        .submit(&envelope(
            &session,
            1,
            None,
            None,
            Mutation::Create { spec: s },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    let prepared = c
        .submit(&envelope(&session, 2, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = c
        .submit(&envelope(
            &session,
            3,
            Some(1),
            Some(&inc),
            Mutation::Activate,
        ))
        .expect("activate");
    let activated = succeeded(&activated).clone();
    assert_eq!(
        activated.pointer("/ready").and_then(Value::as_bool),
        Some(true),
        "activate did not report the job ready: {activated}"
    );
    assert_eq!(
        activated.pointer("/readiness/path").and_then(Value::as_str),
        Some(""),
        "a tcp probe asks for no path: {activated}"
    );
    assert_eq!(
        activated
            .pointer("/readiness/status")
            .and_then(Value::as_u64),
        Some(0),
        "a tcp probe has no HTTP status: {activated}"
    );
    assert!(
        activated
            .pointer("/readiness/status_line")
            .and_then(Value::as_str)
            .is_some_and(|l| l.starts_with("tcp:")),
        "{activated}"
    );
    c.submit(&envelope(
        &session,
        4,
        Some(1),
        Some(&inc),
        Mutation::Stop { grace_secs: 1 },
    ))
    .expect("stop");
}

fn succeeded(op: &Operation) -> &Value {
    match &op.state {
        OperationState::Succeeded { result } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

fn raw_spec(t: &Table, egress: &[&str], ingress: &[&str]) -> Value {
    let mut v = serde_json::to_value(spec(t, egress, ingress, None)).unwrap();
    v["readiness"] = json!({"kind": "http", "port": t.job_serve, "path": "/healthz"});
    v
}

fn wait_for_file(p: &Path, within: Duration) -> String {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(s) = std::fs::read_to_string(p) {
            if !s.is_empty() {
                return s;
            }
        }
        assert!(Instant::now() < deadline, "{} never appeared", p.display());
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Read a slot until it reaches EOF or errors, within `within`. True when it
/// did: the pair is closed and no further byte can cross it.
fn read_to_eof(fd: RawFd, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    let mut buf = [0u8; 256];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match relay::job::recv(fd, &mut buf, left.min(Duration::from_millis(500))) {
            Ok(0) => return true,
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => return true,
        }
    }
}

/// Every interface name and address the host shows, so a test can prove the
/// relay added none. Read from the kernel, not from a tool.
fn host_interfaces() -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir("/sys/class/net")
        .map(|it| {
            it.filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    // The kernel's own routing table, so a new route would show here too.
    if let Ok(routes) = std::fs::read_to_string("/proc/net/route") {
        for line in routes.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 2 {
                out.push(format!("route {} {} {}", f[0], f[1], f[2]));
            }
        }
    }
    out.sort();
    out
}

// ---- the in-process relay fixtures ------------------------------------------
//
// These hold a relay's daemon half in the test process and the job's ends
// beside it, which is exactly what the two halves are. Each pair is still a
// real socketpair, each destination is still a real peer process, and each
// refusal is the one the daemon would answer a job with.

#[derive(Debug)]
struct Direct {
    _tmp: tempfile::TempDir,
    pairs: Pairs,
}

impl Direct {
    /// Build a relay over `decls`, granting `granted`, with `resolver` and
    /// `defeat`. Nothing is launched: this is the daemon's half and the job's
    /// descriptors.
    ///
    /// The arguments are `relay::Setup`'s own fields, so a struct here would
    /// only be a second name for that one.
    #[allow(clippy::too_many_arguments)]
    fn new(
        tag: &str,
        decls: Vec<Declared>,
        granted: &[&str],
        health: Option<u16>,
        resolver: Arc<dyn Resolve>,
        ttl_ms: u64,
        ledger: Option<(Arc<Ledger>, String)>,
        defeat: relay::Defeat,
    ) -> Result<Direct, fastenv::backend::Refusal> {
        Direct::build(
            tag, decls, granted, health, resolver, ttl_ms, ledger, defeat, false,
        )
    }

    /// [`Direct::new`], with `reuse` saying the agent reuses its pairs, as the
    /// daemon says for a launcher that lists `relay-pair-reuse`.
    #[allow(clippy::too_many_arguments)]
    fn build(
        tag: &str,
        decls: Vec<Declared>,
        granted: &[&str],
        health: Option<u16>,
        resolver: Arc<dyn Resolve>,
        ttl_ms: u64,
        ledger: Option<(Arc<Ledger>, String)>,
        defeat: relay::Defeat,
        reuse: bool,
    ) -> Result<Direct, fastenv::backend::Refusal> {
        let tmp = tmpdir(tag);
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut pairs = Setup {
            incarnation: format!("inc-{tag}"),
            declarations: Arc::new(Declarations::load(decls)?),
            granted: granted.iter().map(|s| s.to_string()).collect(),
            health,
            expires_unix_ms: clock.now_ms() + ttl_ms,
            clock,
            resolver,
            ledger,
            defeat,
        }
        .open()?;
        if reuse {
            pairs.reuse_pairs();
        }
        pairs.relay.start()?;
        Ok(Direct { _tmp: tmp, pairs })
    }

    /// Start the relay agent with the job's ends and give them up, which is
    /// what the launcher does: after this only the agent holds one, so the
    /// agent's death is what the daemon sees on its own ends.
    fn start_agent(&mut self) -> u32 {
        let ends = std::mem::take(&mut self.pairs.job_ends);
        let pid = start_relay_agent(&ends, &self.pairs.agent).expect("start the agent");
        drop(ends);
        pid
    }

    /// The job's end of slot `slot` of the endpoint named `name`.
    fn job_fd(&self, name: &str, slot: u32) -> RawFd {
        let row = self
            .pairs
            .agent
            .endpoints
            .iter()
            .find(|e| self.id_of(name) == Some(e.endpoint))
            .unwrap_or_else(|| panic!("no endpoint {name} in the agent table"));
        let at = (row.first_fd - RELAY_FD_BASE) as usize + slot as usize;
        self.pairs.job_ends[at].as_raw_fd()
    }

    fn id_of(&self, name: &str) -> Option<EndpointId> {
        self.pairs.relay.endpoint_ids().get(name).copied()
    }
}

fn egress_decl(name: &str, class: Class, listen: u16, to: u16) -> Declared {
    Declared {
        name: name.to_owned(),
        class,
        protocol: "tcp".to_owned(),
        listen_port: Some(listen),
        to: Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: to,
        },
        slots: 2,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    }
}

/// A destination that changes never moves a live endpoint, and a DNS name that
/// comes to mean another address is refused whole on the next connect, with no
/// fallback to the pinned half.
#[test]
fn a_destination_change_never_moves_a_live_endpoint_and_a_moved_name_is_refused() {
    let tmp = tmpdir("dns");
    let dir = tmp.path();
    let first = PeerProcess::start(dir, "database", "");
    let canary = PeerProcess::start(dir, "canary", "");
    let resolver = Arc::new(FixedResolver::new());
    resolver.set("app-db.internal", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let decl = Declared {
        name: "app-db".to_owned(),
        class: Class::Database,
        protocol: "tcp".to_owned(),
        listen_port: Some(free_port()),
        to: Target::Dns {
            name: "app-db.internal".to_owned(),
            allowed: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port: first.port,
        },
        slots: 2,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    };
    let d = Direct::new(
        "dns",
        vec![decl.clone()],
        &["app-db"],
        None,
        Arc::clone(&resolver) as Arc<dyn Resolve>,
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").expect("the endpoint id");

    // The pinned name resolves and carries work.
    let fd = d.job_fd("app-db", 0);
    let reply = relay::job::open(fd, &Open::of(&id, 0)).expect("open");
    assert!(reply.ok, "{reply:?}");
    relay::job::send(fd, b"INSERT pinned\n").expect("send");
    assert!(first.wait_for("INSERT pinned", Duration::from_secs(10)));

    // The operator edits the table: the same name now points at the canary,
    // with a different port and a different allowed set. The live endpoint's
    // id is a digest of the declaration it was built from, so the edit is a
    // different endpoint, and the live one cannot be re-pointed.
    let mut moved = decl.clone();
    moved.to = Target::Dns {
        name: "app-db.internal".to_owned(),
        allowed: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        port: canary.port,
    };
    assert_ne!(
        id,
        EndpointId::derive(&format!("inc-{}", "dns"), &moved),
        "an edited declaration must be a different endpoint"
    );
    // The second, still-unspent pair of the live endpoint goes where the live
    // declaration said, not where the edit says.
    let fd2 = d.job_fd("app-db", 1);
    let reply = relay::job::open(fd2, &Open::of(&id, 1)).expect("open");
    assert!(reply.ok, "{reply:?}");
    relay::job::send(fd2, b"INSERT after-the-edit\n").expect("send");
    assert!(first.wait_for("INSERT after-the-edit", Duration::from_secs(10)));
    assert!(
        canary.untouched(),
        "an edited declaration moved a live endpoint: {:?}",
        canary.lines()
    );

    // The name itself comes to mean one pinned and one other address. The
    // answer is refused whole: the pinned half is not a safe reading of a
    // changed name, and there is no fallback.
    resolver.set(
        "app-db.internal",
        vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(10, 11, 12, 13)),
        ],
    );
    let d2 = Direct::new(
        "dns2",
        vec![decl.clone()],
        &["app-db"],
        None,
        Arc::clone(&resolver) as Arc<dyn Resolve>,
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id2 = d2.id_of("app-db").unwrap();
    let fd = d2.job_fd("app-db", 0);
    let reply = relay::job::open(fd, &Open::of(&id2, 0)).expect("open");
    assert!(!reply.ok, "a moved name was carried: {reply:?}");
    let refusal = reply.refusal.expect("a refusal");
    assert!(
        refusal.reason.starts_with(relay::DNS_NOT_DECLARED),
        "{refusal}"
    );
    assert_eq!(
        refusal.missing_capability.as_deref(),
        Some("relay:dns-not-declared")
    );
    let stats = d2.pairs.relay.stats();
    assert_eq!(stats.opened, 0);
    assert!(stats.connected.is_empty(), "{stats:?}");

    // A name that resolves to nothing is its own refusal, not a retry.
    resolver.set("app-db.internal", vec![]);
    let fd = d2.job_fd("app-db", 1);
    let reply = relay::job::open(fd, &Open::of(&id2, 1)).expect("open");
    assert!(reply
        .refusal
        .expect("a refusal")
        .reason
        .starts_with(relay::DNS_UNRESOLVED));
    assert!(canary.untouched());
    let _ = dir;
}

/// An egress slot waits for the job's open for the job's whole life, not for a
/// fixed time after setup: a job that calls out for the first time 31 seconds
/// after it was prepared is served (FENV-N-3). Defeat run: give the open wait
/// back its 30 second bound and the slot threads have returned before the open.
#[test]
fn a_first_outbound_connection_at_31_seconds_after_prepare_succeeds() {
    let tmp = tmpdir("late-open");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let decl = egress_decl("app-db", Class::Database, free_port(), db.port);
    let d = Direct::new(
        "late-open",
        vec![decl],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        SERVED_TTL_MS,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    assert_eq!(d.pairs.relay.running_threads(), 2, "one thread per slot");

    std::thread::sleep(Duration::from_secs(31));
    assert_eq!(
        d.pairs.relay.agent_gone(),
        0,
        "a slot gave up waiting for the job's open"
    );
    assert_eq!(
        d.pairs.relay.running_threads(),
        2,
        "a slot thread returned before the job opened"
    );

    let fd = d.job_fd("app-db", 0);
    let reply = relay::job::open(fd, &Open::of(&id, 0)).expect("open");
    assert!(reply.ok, "{reply:?}");
    relay::job::send(fd, b"INSERT at 31 seconds\n").expect("send");
    assert!(db.wait_for("INSERT at 31 seconds", Duration::from_secs(10)));
    let _ = dir;
}

/// A destination that answers with a TCP reset ends the pair: the job's end
/// reads EOF and the pump's thread returns, even while the job keeps its end
/// open (FENV-N-4).
#[test]
fn a_destination_reset_ends_the_pump_thread() {
    // The destination reads one line, then closes with a zero linger, which
    // the kernel sends as a reset.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let (got_tx, got_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .expect("read a line");
        let off = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: a setsockopt on a socket this thread owns, from a valid struct.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&off as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        drop(stream);
        let _ = got_tx.send(line);
    });
    let decl = egress_decl("app-db", Class::Database, free_port(), port);
    let d = Direct::new(
        "reset",
        vec![decl],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        SERVED_TTL_MS,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    let before = d.pairs.relay.running_threads();
    assert_eq!(before, 2, "one thread per slot");

    let fd = d.job_fd("app-db", 0);
    assert!(relay::job::open(fd, &Open::of(&id, 0)).expect("open").ok);
    relay::job::send(fd, b"hello\n").expect("send");
    assert_eq!(
        got_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the destination read"),
        "hello\n"
    );

    // The job keeps its end open and never writes again. The pair must still
    // end: the job reads EOF, and the slot's thread returns.
    assert!(
        read_to_eof(fd, Duration::from_secs(5)),
        "the job's end never saw the destination's reset"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while d.pairs.relay.running_threads() > before - 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        d.pairs.relay.running_threads(),
        before - 1,
        "the pump thread did not end after the destination reset"
    );
    assert_eq!(d.pairs.relay.live_pairs(), 0);
    assert_eq!(d.pairs.relay.stats().live, 0);
}

/// A resolver that holds every lookup until it is let go, so a test can act
/// while a slot is past admission and not yet live.
struct GatedResolver {
    to: SocketAddr,
    entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    open: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

impl Resolve for GatedResolver {
    fn resolve(&self, _name: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.wake.wait(open).unwrap();
        }
        Ok(vec![self.to])
    }
}

/// A revoke that lands while a slot is mid-connect (admitted, not yet live)
/// still reaches it: the pair never goes live and no byte crosses it
/// (FENV-N-5).
#[test]
fn a_revoke_during_connect_lets_no_byte_flow() {
    let tmp = tmpdir("revoke-connect");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let resolver = Arc::new(GatedResolver {
        to: localhost(db.port),
        entered: std::sync::Mutex::new(Some(entered_tx)),
        open: std::sync::Mutex::new(false),
        wake: std::sync::Condvar::new(),
    });
    let decl = Declared {
        name: "app-db".to_owned(),
        class: Class::Database,
        protocol: "tcp".to_owned(),
        listen_port: Some(free_port()),
        to: Target::Dns {
            name: "app-db.internal".to_owned(),
            allowed: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port: db.port,
        },
        slots: 2,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    };
    let d = Direct::new(
        "revoke-connect",
        vec![decl],
        &["app-db"],
        None,
        Arc::clone(&resolver) as Arc<dyn Resolve>,
        SERVED_TTL_MS,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    let fd = d.job_fd("app-db", 0);

    // The job opens; the slot is admitted and held at its destination lookup.
    let opener = std::thread::spawn(move || relay::job::open(fd, &Open::of(&id, 0)));
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the slot reached its connect");
    assert_eq!(d.pairs.relay.live_pairs(), 0, "not live yet");

    // The operator revokes mid-connect, then the connect completes.
    d.pairs.relay.revoke();
    *resolver.open.lock().unwrap() = true;
    resolver.wake.notify_all();

    let reply = opener.join().expect("the opener");
    assert!(
        !matches!(&reply, Ok(r) if r.ok),
        "a pair revoked mid-connect was opened: {reply:?}"
    );
    let _ = relay::job::send(fd, b"INSERT after-revocation\n");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !db.lines().iter().any(|l| l.contains("after-revocation")),
        "a pair revoked mid-connect carried bytes: {:?}",
        db.lines()
    );
    assert_eq!(
        d.pairs.relay.live_pairs(),
        0,
        "no pair is live after revoke"
    );
    assert_eq!(d.pairs.relay.stats().live, 0);
    let _ = dir;
}

/// Revocation closes a pair that is already carrying bytes, and refuses every
/// open after it. Expiry does the same without anyone acting.
#[test]
fn revocation_closes_a_pair_in_flight_and_refuses_the_next_open() {
    let tmp = tmpdir("revoke");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let decl = egress_decl("app-db", Class::Database, free_port(), db.port);
    let d = Direct::new(
        "revoke",
        vec![decl],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();

    let fd = d.job_fd("app-db", 0);
    assert!(relay::job::open(fd, &Open::of(&id, 0)).expect("open").ok);
    relay::job::send(fd, b"INSERT before\n").expect("send");
    assert!(db.wait_for("INSERT before", Duration::from_secs(10)));

    // The operator revokes while the pair is live.
    d.pairs.relay.revoke();

    // The live pair is closed both ways: whatever was already delivered is
    // all there is, the job's end then reads EOF, and a write on it reaches
    // nothing. Bytes that had already crossed are not un-sent; what revocation
    // guarantees is that no further byte is carried.
    assert!(
        read_to_eof(fd, Duration::from_secs(5)),
        "a revoked pair never reached EOF"
    );
    let _ = relay::job::send(fd, b"INSERT after-revocation\n");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !db.lines().iter().any(|l| l.contains("after-revocation")),
        "a revoked pair carried bytes: {:?}",
        db.lines()
    );

    // The next open is refused by name, and nothing is opened for it.
    let fd2 = d.job_fd("app-db", 1);
    let reply = relay::job::open(fd2, &Open::of(&id, 1)).expect("open");
    assert!(reply
        .refusal
        .expect("a refusal")
        .reason
        .starts_with(relay::RELAY_REVOKED));

    // Expiry needs nobody to act: a grant whose window has passed opens
    // nothing.
    let decl = egress_decl("app-db", Class::Database, free_port(), db.port);
    let expiring = Direct::new(
        "expire",
        vec![decl],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        400,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = expiring.id_of("app-db").unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let fd = expiring.job_fd("app-db", 0);
    let reply = relay::job::open(fd, &Open::of(&id, 0)).expect("open");
    assert!(
        reply
            .refusal
            .as_ref()
            .expect("a refusal")
            .reason
            .starts_with(relay::RELAY_EXPIRED),
        "{reply:?}"
    );
    let _ = dir;
}

/// A dead relay agent leaves the job with no network at all, and closing the
/// daemon's half ends every pair, spent or not. Neither is answered with a
/// weaker path.
#[test]
fn a_dead_agent_leaves_the_job_with_no_network_and_a_closed_relay_ends_every_pair() {
    let tmp = tmpdir("death");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let listen = free_port();
    let decl = egress_decl("app-db", Class::Database, listen, db.port);

    // A real agent process, holding the job's ends.
    let mut d = Direct::new(
        "death",
        vec![decl.clone()],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let agent = d.start_agent();
    // The job reaches the database through the agent's loopback listener.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut s = loop {
        match TcpStream::connect_timeout(&localhost(listen), Duration::from_millis(200)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("the agent never listened on 127.0.0.1:{listen}: {e}"),
        }
    };
    s.write_all(b"INSERT through-the-agent\n").unwrap();
    s.flush().unwrap();
    assert!(db.wait_for("INSERT through-the-agent", Duration::from_secs(10)));
    drop(s);

    // The agent dies. The job has no listener left, so its own connect fails:
    // nothing substitutes a host path for it.
    // SAFETY: the agent this test started.
    unsafe {
        libc::kill(agent as i32, libc::SIGKILL);
        let mut st = 0;
        libc::waitpid(agent as i32, &mut st, 0);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match TcpStream::connect_timeout(&localhost(listen), Duration::from_millis(200)) {
            Err(_) => break,
            Ok(_) if Instant::now() >= deadline => {
                panic!("the dead agent's listener still accepts")
            }
            Ok(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    // The daemon sees the agent gone on the slots it was waiting on, and says
    // so rather than pretending a pair exists.
    let deadline = Instant::now() + Duration::from_secs(10);
    while d.pairs.relay.agent_gone() == 0 {
        assert!(
            Instant::now() < deadline,
            "the daemon never noticed the agent was gone"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Closing the daemon's half ends every pair, spent or not: the daemon
    // holds the only daemon-side ends, so there is nothing left to carry
    // bytes and nothing for the job to open.
    let d2 = Direct::new(
        "death2",
        vec![egress_decl("app-db", Class::Database, free_port(), db.port)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d2.id_of("app-db").unwrap();
    let live = d2.job_fd("app-db", 0);
    let unspent = d2.job_fd("app-db", 1);
    assert!(relay::job::open(live, &Open::of(&id, 0)).expect("open").ok);
    d2.pairs.relay.close();
    assert!(
        read_to_eof(live, Duration::from_secs(5)),
        "a pair outlived the relay that held it"
    );
    assert!(
        relay::job::open(unspent, &Open::of(&id, 1)).is_err()
            || read_to_eof(unspent, Duration::from_secs(5)),
        "an unspent pair outlived the relay that held it"
    );
    let _ = dir;
}

/// A daemon that dies takes the job's whole network with it: it held the only
/// daemon-side ends and the only ingress listener, and the relay agent it
/// started dies with it. Nothing survives to carry a byte, and nothing weaker
/// stands in.
#[test]
fn a_daemon_that_dies_takes_the_jobs_network_with_it() {
    let tmp = tmpdir("daemon-death");
    let dir = tmp.path();
    let queue = PeerProcess::start(dir, "queue", "JOB render-1");
    let db = PeerProcess::start(dir, "database", "");
    let collector = PeerProcess::start(dir, "collector", "");
    let t = table(queue.port, db.port, collector.port);
    let done = dir.join("worker.report");
    let mut d = start_daemon(dir, &t, &done, &[]);
    let c = d.client();
    let session = SessionId::parse(&uuid(910)).unwrap();
    let s = spec(&t, &["app-db"], &["web"], None);
    c.submit(&envelope(
        &session,
        1,
        None,
        None,
        Mutation::Create { spec: s },
    ))
    .expect("create");
    let prepared = c
        .submit(&envelope(&session, 2, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    c.submit(&envelope(
        &session,
        3,
        Some(1),
        Some(&inc),
        Mutation::Activate,
    ))
    .expect("activate");
    assert!(
        db.wait_for("INSERT render-1", Duration::from_secs(30)),
        "the job never worked through the relay: {:?}",
        db.lines()
    );
    // The declared ingress carries while the daemon lives.
    let mut ing = TcpStream::connect_timeout(&localhost(t.host_ingress), Duration::from_secs(10))
        .expect("the declared ingress");
    ing.write_all(
        b"alive
",
    )
    .unwrap();
    ing.flush().unwrap();
    ing.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut back = String::new();
    BufReader::new(ing.try_clone().unwrap())
        .read_line(&mut back)
        .expect("a reply");
    assert_eq!(back.trim_end(), "HELLO alive");
    drop(ing);

    // The machine takes the daemon: SIGKILL, no shutdown.
    let _ = d.child.kill();
    let _ = d.child.wait();

    // The ingress listener went with it, and so did the agent, so the job's
    // own loopback ports carry nothing either.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let gone =
            TcpStream::connect_timeout(&localhost(t.host_ingress), Duration::from_millis(200))
                .is_err();
        if gone {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the declared ingress outlived the daemon"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let gone =
            TcpStream::connect_timeout(&localhost(t.job_db), Duration::from_millis(200)).is_err();
        if gone {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the relay agent outlived the daemon that started it"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// An unsupported protocol, an unsupported host form, a non-loopback listener
/// and a destination nothing accepts are each refused by name, and none of
/// them has a fallback.
#[test]
fn an_unsupported_host_or_protocol_is_refused_with_no_fallback() {
    let tmp = tmpdir("unsupported");
    let dir = tmp.path();
    let canary = PeerProcess::start(dir, "canary", "");

    // A declaration naming anything but TCP is refused at load, so no pair of
    // it ever exists.
    for proto in ["udp", "quic", "unix", "http", "dns"] {
        let mut decl = egress_decl("app-db", Class::Database, free_port(), 9);
        decl.protocol = proto.to_owned();
        let r = Declarations::load(vec![decl]).expect_err("{proto} has no relay");
        assert!(
            r.reason.starts_with(relay::PROTOCOL_UNSUPPORTED),
            "{proto}: {r}"
        );
        assert_eq!(
            r.missing_capability.as_deref(),
            Some("relay:protocol-unsupported")
        );
    }

    // A host form this relay does not carry: a URL, a wildcard, a path, a
    // host:port string. None is a plain DNS name.
    for host in [
        "http://db.internal",
        "*.internal",
        "/var/run/db.sock",
        "db.internal:5432",
        "db..internal",
        "-db.internal",
    ] {
        let mut decl = egress_decl("app-db", Class::Database, free_port(), 5432);
        decl.to = Target::Dns {
            name: host.to_owned(),
            allowed: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            port: 5432,
        };
        let r = Declarations::load(vec![decl]).expect_err("an unsupported host");
        assert!(r.reason.starts_with(relay::HOST_UNSUPPORTED), "{host}: {r}");
    }

    // A declared ingress is bound on loopback and nowhere else. The relay only
    // ever binds 127.0.0.1, so a port already held is a named refusal and not
    // a wider bind.
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let port = held.local_addr().unwrap().port();
    let r = Direct::new(
        "ingress-busy",
        vec![Declared {
            name: "web".to_owned(),
            class: Class::Ingress,
            protocol: "tcp".to_owned(),
            listen_port: Some(port),
            to: Target::JobPort { port: 8080 },
            slots: 1,
            max_connections: None,
            max_buffer_bytes: 65536,
            health_paths: vec![],
        }],
        &["web"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect_err("a port already held");
    assert!(r.reason.starts_with(relay::LISTEN_NOT_LOOPBACK), "{r}");

    // A declared destination nothing accepts is a named refusal on the pair,
    // and the pair is spent rather than retried somewhere else.
    let dead = free_port();
    let d = Direct::new(
        "unreachable",
        vec![egress_decl("app-db", Class::Database, free_port(), dead)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    let reply = relay::job::open(d.job_fd("app-db", 0), &Open::of(&id, 0)).expect("open");
    assert!(reply
        .refusal
        .expect("a refusal")
        .reason
        .starts_with(relay::DESTINATION_UNREACHABLE));
    assert!(canary.untouched());

    // A health path outside the declared scope is refused by name, and the
    // scoped one is the only one ever asked for.
    // This test binds the job port itself, so it takes the port the kernel
    // gives it: a port picked free and bound again later can be taken by
    // another process in between (seen under load, 6 November 2026).
    let listener = TcpListener::bind("127.0.0.1:0").expect("a job port");
    let serve = listener.local_addr().expect("the job port").port();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { continue };
            let mut line = String::new();
            let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut line);
            let body = if line.starts_with("GET /healthz ") {
                "HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok"
            } else {
                "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n"
            };
            let _ = s.write_all(body.as_bytes());
        }
    });
    let mut d = Direct::new(
        "health",
        vec![Declared {
            name: "web-health".to_owned(),
            class: Class::Health,
            protocol: "tcp".to_owned(),
            listen_port: None,
            to: Target::JobPort { port: serve },
            slots: 4,
            max_connections: None,
            max_buffer_bytes: 4096,
            health_paths: vec!["/healthz".to_owned()],
        }],
        &[],
        Some(serve),
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let agent = d.start_agent();
    let ok = d
        .pairs
        .relay
        .wait_ready("web-health", "/healthz", Duration::from_secs(10))
        .expect("the scoped path");
    assert!(ok.ready, "{ok:?}");
    assert_eq!(ok.status, 200);
    let refused = d
        .pairs
        .relay
        .probe("web-health", "/admin", Duration::from_secs(5))
        .expect_err("an unscoped path");
    assert!(
        refused.reason.starts_with(relay::HEALTH_PATH_NOT_SCOPED),
        "{refused}"
    );
    let unknown = d
        .pairs
        .relay
        .probe("not-declared", "/healthz", Duration::from_secs(5))
        .expect_err("an undeclared endpoint");
    assert!(
        unknown.reason.starts_with(relay::HEALTH_NOT_DECLARED),
        "{unknown}"
    );
    // SAFETY: the agent this test started.
    unsafe {
        libc::kill(agent as i32, libc::SIGKILL);
        let mut st = 0;
        libc::waitpid(agent as i32, &mut st, 0);
    }
    drop(held);
    let _ = dir;
}

/// The relay's pairs, buffers and agent process are charged up the grant
/// chain, and a grant too small for them gets no pair at all.
#[test]
fn a_relay_is_charged_to_the_budget_and_a_grant_too_small_gets_none() {
    let tmp = tmpdir("budget");
    let dir = tmp.path();
    let reserve = Resources {
        memory_bytes: 1 << 20,
        cpu_millis: 100,
        pids: 8,
        containers: 1,
        pulls: 1,
        expanded_bytes: 1 << 20,
        writable_bytes: 1 << 20,
        log_bytes: 1 << 20,
        records: 64,
        streams: 1,
        connections: 2,
        network_buffer_bytes: 1 << 20,
    };
    let domain = DomainConfig {
        capacity: Resources {
            memory_bytes: 1 << 30,
            cpu_millis: 8_000,
            pids: 1_024,
            containers: 16,
            pulls: 4,
            expanded_bytes: 1 << 30,
            writable_bytes: 1 << 30,
            log_bytes: 1 << 26,
            records: 4_096,
            streams: 16,
            connections: 64,
            network_buffer_bytes: 8 << 20,
        },
        control_plane: reserve,
        headroom: reserve,
    };
    let ledger = Arc::new(Ledger::open(&dir.join("admission"), domain).expect("the ledger"));
    let budget = domain.work_budget().expect("a work budget");
    ledger
        .add_grant(fastenv::quota::admission::DOMAIN, "grant-root", budget)
        .expect("the grant node");

    let d = Direct::new(
        "budget",
        vec![egress_decl("app-db", Class::Database, free_port(), 9)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        Some((Arc::clone(&ledger), "grant-root".to_owned())),
        relay::Defeat::None,
    )
    .expect("setup");
    let used = ledger.usage("grant-root").expect("usage");
    assert_eq!(used.connections, 2, "two pairs, two connections");
    assert_eq!(used.network_buffer_bytes, 2 * 65536 * 2);
    assert_eq!(used.pids, 1, "the agent process is charged");
    d.pairs.relay.close();
    let used = ledger.usage("grant-root").expect("usage");
    assert_eq!(used.connections, 0);
    assert_eq!(used.network_buffer_bytes, 0);
    assert_eq!(used.pids, 0);

    // A narrow grant node: the relay is refused by name and nothing is made.
    let narrow = Resources {
        connections: 1,
        network_buffer_bytes: 1 << 20,
        pids: 4,
        ..budget
    };
    ledger
        .add_grant("grant-root", "grant-narrow", narrow)
        .expect("a narrow grant");
    let r = Direct::new(
        "budget-narrow",
        vec![egress_decl("app-db", Class::Database, free_port(), 9)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        Some((Arc::clone(&ledger), "grant-narrow".to_owned())),
        relay::Defeat::None,
    )
    .expect_err("a relay the grant cannot hold");
    assert!(r.reason.starts_with(relay::RELAY_BUDGET), "{r}");
    assert_eq!(
        ledger.usage("grant-narrow").map(|u| u.connections),
        Some(0),
        "a refused relay charges nothing"
    );

    // The whole-grant pair bound holds whatever the table says.
    let mut wide = egress_decl("app-db", Class::Database, free_port(), 9);
    wide.slots = relay::MAX_SLOTS_PER_GRANT;
    let mut more = egress_decl("queue-api", Class::Queue, free_port(), 9);
    more.slots = 1;
    let r = Direct::new(
        "budget-wide",
        vec![wide, more],
        &["app-db", "queue-api"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect_err("past the pair bound");
    assert!(r.reason.starts_with(relay::TOO_MANY_SLOTS), "{r}");
}

/// Every pair is made at setup and never afterwards: once an endpoint's pairs
/// are spent, there is no further connection and no descriptor is created for
/// one. And no control message — no descriptor — ever arrives on a slot.
#[test]
fn the_pairs_are_the_bound_and_no_descriptor_is_ever_sent() {
    let tmp = tmpdir("bound");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let d = Direct::new(
        "bound",
        vec![egress_decl("app-db", Class::Database, free_port(), db.port)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    for slot in 0..2u32 {
        let fd = d.job_fd("app-db", slot);
        let reply = relay::job::open(fd, &Open::of(&id, slot)).expect("open");
        assert!(reply.ok, "slot {slot}: {reply:?}");
        relay::job::send(fd, format!("INSERT row-{slot}\n").as_bytes()).expect("send");
        assert!(db.wait_for(&format!("INSERT row-{slot}"), Duration::from_secs(10)));
        // Nothing but bytes crosses a slot: no descriptor travels with them.
        assert_eq!(
            relay::job::control_messages_waiting(fd).expect("peek"),
            0,
            "a descriptor arrived on slot {slot}"
        );
    }
    assert!(!d.pairs.relay.has_slot("app-db"), "both pairs are spent");
    // A third open has no pair to use: the daemon never made one, and there is
    // no way to ask for one.
    assert_eq!(d.pairs.job_ends.len(), 2);
    assert_eq!(d.pairs.agent.fd_count(), 2);
    let _ = dir;
}

// ---- one job calls another job's service on the same port -------------------

/// The job-side port both jobs use: service S listens on it, and worker W
/// reaches S on it.
const SAME_PORT: u16 = 8091;
/// The port of W's own readiness server.
const W_HEALTH_PORT: u16 = 8092;
const SAME_PORT_S: &str = "same-port-s";
const SAME_PORT_W: &str = "same-port-w";
const S_HELPER: &str = "network_relay_same_port_service_helper";
const W_HELPER: &str = "network_relay_same_port_worker_helper";
/// Set in a job's environment to run one of the two helpers. The fixture jobs
/// inherit it from the daemon, and the grant-host jobs are delivered it.
const SAME_PORT_RUN: &str = "FASTENV_NR_SAME_PORT";
/// The file W writes what it read to. S writes `<file>.serving` once it listens.
const SAME_PORT_REPORT: &str = "FASTENV_NR_SAME_PORT_REPORT";

/// What W must read: S's index, which is the absolute URL of S's second page
/// on S's own port, and then that page.
const SAME_PORT_READ: &str = "index http://127.0.0.1:8091/page/2\nfollowed page 2";

/// Serve HTTP on this job's loopback port `port`: a health path, an index that
/// answers with the absolute URL of page 2 on [`SAME_PORT`], and that page.
fn serve_pages(helper: &str, port: u16) {
    let listener = TcpListener::bind(in_job(helper, port)).expect("the job's own port");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut line = String::new();
                let mut r = BufReader::new(stream.try_clone().expect("clone"));
                if r.read_line(&mut line).is_err() {
                    return;
                }
                // Read the rest of the head, so the close below carries no
                // reset for bytes left unread.
                let mut header = String::new();
                while r.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                let (status, body) = match line.split_whitespace().nth(1) {
                    Some("/healthz") => ("200 OK", "ready".to_owned()),
                    Some("/") => ("200 OK", format!("http://127.0.0.1:{SAME_PORT}/page/2")),
                    Some("/page/2") => ("200 OK", "page 2".to_owned()),
                    _ => ("404 Not Found", String::new()),
                };
                let reply = format!(
                    "HTTP/1.0 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
            });
        }
    });
}

/// W's GET of an absolute `http://127.0.0.1:<port>/<path>` URL, from inside its
/// job. The reply's body, or why there is none.
fn get_in_job(url: &str) -> Result<String, String> {
    let rest = url
        .strip_prefix("http://127.0.0.1:")
        .ok_or_else(|| format!("not a loopback URL: {url:?}"))?;
    let (port, path) = rest.split_once('/').ok_or("a URL with no path")?;
    let port: u16 = port.parse().map_err(|_| format!("no port in {url:?}"))?;
    let to = in_job(W_HELPER, port);
    let mut s = TcpStream::connect_timeout(&to, Duration::from_secs(10))
        .map_err(|e| format!("connect {to}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    write!(s, "GET /{path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut reply = String::new();
    s.read_to_string(&mut reply).map_err(|e| e.to_string())?;
    match reply.split_once("\r\n\r\n") {
        Some((head, body)) if head.starts_with("HTTP/1.0 200 ") => Ok(body.to_owned()),
        _ => Err(format!("{url} answered {reply:?}")),
    }
}

fn publish(report: &Path, text: &str) {
    let tmp = report.with_extension("tmp");
    std::fs::write(&tmp, text).expect("write");
    std::fs::rename(&tmp, report).expect("publish");
}

/// Service S: not a test. It listens on its own 127.0.0.1:8091.
#[test]
fn network_relay_same_port_service_helper() {
    if std::env::var(SAME_PORT_RUN).as_deref() != Ok("1") {
        return;
    }
    let report = PathBuf::from(std::env::var_os(SAME_PORT_REPORT).expect("the report"));
    serve_pages(S_HELPER, SAME_PORT);
    publish(&report.with_extension("serving"), "serving");
    std::thread::sleep(Duration::from_secs(120));
}

/// Worker W: not a test. It reads S's index on 127.0.0.1:8091 inside its own
/// job and follows the absolute URL the index answers with.
#[test]
fn network_relay_same_port_worker_helper() {
    if std::env::var(SAME_PORT_RUN).as_deref() != Ok("1") {
        return;
    }
    let report = PathBuf::from(std::env::var_os(SAME_PORT_REPORT).expect("the report"));
    serve_pages(W_HELPER, W_HEALTH_PORT);
    let index = get_in_job(&format!("http://127.0.0.1:{SAME_PORT}/"));
    let followed = index.clone().and_then(|url| get_in_job(&url));
    let word = |r: Result<String, String>| r.unwrap_or_else(|e| format!("failed: {e}"));
    publish(
        &report,
        &format!("index {}\nfollowed {}", word(index), word(followed)),
    );
    std::thread::sleep(Duration::from_secs(120));
}

/// The relay table of the consumer finding's refusal a, with a health endpoint
/// for each job's own server: egress `a` from job port 8091 to the host port
/// `host`, and ingress `b` from that host port to job port 8091.
fn same_port_table(host: u16) -> Value {
    let endpoint = |name: &str, class: &str, listen: Option<u16>, to: Value| {
        let mut e = json!({
            "name": name, "class": class, "protocol": "tcp", "to": to,
            "slots": 8, "max_buffer_bytes": 65_536,
        });
        if let Some(port) = listen {
            e["listen_port"] = json!(port);
        }
        if class == "health" {
            e["health_paths"] = json!(["/healthz"]);
        }
        e
    };
    let job = |port: u16| json!({"kind": "job_port", "port": port});
    json!([
        endpoint(
            "a",
            "queue",
            Some(SAME_PORT),
            json!({"kind": "addr", "addr": "127.0.0.1", "port": host}),
        ),
        endpoint("b", "ingress", Some(host), job(SAME_PORT)),
        endpoint("s-health", "health", None, job(SAME_PORT)),
        endpoint("w-health", "health", None, job(W_HEALTH_PORT)),
    ])
}

/// The spec of S (granted `b`) or of W (granted `a`) over `base`.
fn same_port_spec(
    mut base: ServiceSpec,
    program: &str,
    helper: &str,
    egress: &[&str],
    ingress: &[&str],
    health: u16,
) -> ServiceSpec {
    base.command = [
        program,
        "--exact",
        helper,
        "--nocapture",
        "--test-threads=1",
    ]
    .map(str::to_owned)
    .to_vec();
    base.network = NetworkSpec {
        egress: egress.iter().map(|s| s.to_string()).collect(),
        ingress: ingress.iter().map(|s| s.to_string()).collect(),
    };
    base.readiness = Some(ReadinessProbe::Http {
        deadline_secs: None,
        port: health,
        path: "/healthz".into(),
    });
    base
}

/// Create, prepare and activate `spec` as `service`, require it ready, and
/// return once `done` exists.
fn run_until(
    client: &WireBackend<UnixTransport>,
    request: &mut u64,
    service: &str,
    spec: ServiceSpec,
    done: &Path,
) {
    let session = SessionId::parse(&uuid(950)).unwrap();
    let mut submit = |generation: Option<u64>, inc: Option<&IncarnationId>, body: Mutation| {
        *request += 1;
        let mut e = envelope(&session, *request, generation, inc, body);
        e.scope.service_id = ServiceId::parse(service).unwrap();
        let op = client
            .submit(&e)
            .unwrap_or_else(|e| panic!("{service}: {e}"));
        succeeded(&op).clone()
    };
    submit(None, None, Mutation::Create { spec });
    let prepared = submit(Some(1), None, Mutation::Prepare);
    let inc = IncarnationId::parse(prepared["incarnation"].as_str().unwrap()).unwrap();
    let activated = submit(Some(1), Some(&inc), Mutation::Activate);
    assert_eq!(
        activated.pointer("/ready").and_then(Value::as_bool),
        Some(true),
        "{service} was not reported ready: {activated}"
    );
    wait_for_file(done, Duration::from_secs(30));
}

/// Job W granted `a` connects to 127.0.0.1:8091 inside its job and reads the
/// reply of service S granted `b`, which listens on its own 127.0.0.1:8091.
/// One grant that holds both is refused at create.
///
/// The launcher is the fixture, which unshares no network namespace, so each
/// job's port space is the fixture's stand-in ([`port_space`]). The run with
/// real namespaces is
/// `grant_host_a_job_follows_another_services_absolute_url_on_the_same_port`.
#[test]
fn a_job_reaches_another_jobs_service_on_the_same_port() {
    let tmp = tmpdir("same-port");
    let dir = tmp.path();
    let spaces = dir.join("ports");
    std::fs::create_dir_all(&spaces).unwrap();
    let mut t = table(9, 9, 9);
    t.json = same_port_table(free_port()).to_string();
    let report = dir.join("w.report");
    let d = start_daemon(
        dir,
        &t,
        &report,
        &[
            (PORTSPACE, spaces.to_str().unwrap()),
            (SAME_PORT_RUN, "1"),
            (SAME_PORT_REPORT, report.to_str().unwrap()),
        ],
    );
    let c = d.client();
    let exe = std::env::current_exe().unwrap();
    let program = exe.to_str().unwrap();
    let base = || spec(&t, &[], &[], None);

    let crossed = same_port_spec(base(), program, W_HELPER, &["a"], &["b"], W_HEALTH_PORT);
    let mut e = envelope(
        &SessionId::parse(&uuid(950)).unwrap(),
        1,
        None,
        None,
        Mutation::Create { spec: crossed },
    );
    e.scope.service_id = ServiceId::parse(SAME_PORT_W).unwrap();
    let refusal = c.submit(&e).expect_err("a crossed grant").to_string();
    for word in [relay::HOST_UNSUPPORTED, "8091", "\"a\"", "\"b\""] {
        assert!(refusal.contains(word), "{word} is not named: {refusal}");
    }

    let mut request = 1;
    run_until(
        &c,
        &mut request,
        SAME_PORT_S,
        same_port_spec(base(), program, S_HELPER, &[], &["b"], SAME_PORT),
        &report.with_extension("serving"),
    );
    run_until(
        &c,
        &mut request,
        SAME_PORT_W,
        same_port_spec(base(), program, W_HELPER, &["a"], &[], W_HEALTH_PORT),
        &report,
    );
    assert_eq!(
        wait_for_file(&report, Duration::from_secs(1)),
        SAME_PORT_READ
    );
    // Each job was given job port 8091 by the daemon, on a port space of its own.
    let space = |helper: &str| in_job_under(&spaces, helper, SAME_PORT);
    assert_ne!(space(S_HELPER), space(W_HELPER));
}

/// The port the fixture stood job port `port` of `helper` on, under `spaces`.
fn in_job_under(spaces: &Path, helper: &str, port: u16) -> String {
    std::fs::read_to_string(spaces.join(helper))
        .expect("the port space")
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{port} ")).map(str::to_owned))
        .unwrap_or_else(|| panic!("{helper} was given no job port {port}"))
}

// ---- pairs reused after close ------------------------------------------------
//
// `slots` bounds the connections an endpoint carries at once under an agent
// that reuses its pairs (`fastenv-relay-pairs-reused-after-close`).

/// A server standing where the job's own port is, serving each connection with
/// `serve` on a thread. The fixture shares the host's network namespace, so the
/// agent reaches it on loopback.
fn job_server(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let serve = Arc::new(serve);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let serve = Arc::clone(&serve);
            std::thread::spawn(move || serve(stream));
        }
    });
    port
}

/// Answer every line with `HELLO <line>` until the client stops sending.
fn greet(stream: TcpStream) {
    let mut w = stream.try_clone().expect("clone");
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    while r.read_line(&mut line).is_ok_and(|n| n > 0) {
        if w.write_all(format!("HELLO {line}").as_bytes()).is_err() {
            return;
        }
        line.clear();
    }
}

fn ingress_decl(listen: u16, job: u16, slots: u32) -> Declared {
    Declared {
        name: "web".to_owned(),
        class: Class::Ingress,
        protocol: "tcp".to_owned(),
        listen_port: Some(listen),
        to: Target::JobPort { port: job },
        slots,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    }
}

/// One ingress relay with a real agent process in front of `job`.
fn ingress_relay(tag: &str, decl: Declared, reuse: bool, defeat: relay::Defeat) -> (Direct, u32) {
    let mut d = Direct::build(
        tag,
        vec![decl],
        &["web"],
        None,
        Arc::new(SystemResolver),
        SERVED_TTL_MS,
        None,
        defeat,
        reuse,
    )
    .expect("setup");
    let agent = d.start_agent();
    (d, agent)
}

fn stop_agent(agent: u32) {
    // SAFETY: a kill and a reap of the exact pid this test started.
    unsafe {
        libc::kill(agent as i32, libc::SIGKILL);
        libc::waitpid(agent as i32, std::ptr::null_mut(), 0);
    }
}

fn client(port: u16) -> TcpStream {
    let s = TcpStream::connect_timeout(&localhost(port), Duration::from_secs(10)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s
}

/// Send one line and read one back. An empty answer is a closed connection.
fn exchange_line(s: &mut TcpStream, line: &str) -> String {
    let _ = s.write_all(format!("{line}\n").as_bytes());
    let mut out = String::new();
    let _ = BufReader::new(s.try_clone().expect("clone")).read_line(&mut out);
    out.trim_end().to_owned()
}

fn refused_times(d: &Direct, reason: &str) -> u64 {
    d.pairs
        .relay
        .stats()
        .reasons
        .get(reason)
        .copied()
        .unwrap_or(0)
}

/// One HTTP request on its own connection: the whole reply.
fn get_health(port: u16) -> String {
    let mut s = client(port);
    s.write_all(b"GET /healthz HTTP/1.0\r\n\r\n").expect("send");
    let mut reply = String::new();
    s.read_to_string(&mut reply).expect("the reply");
    reply
}

/// The daemon serving [`table`] with its `web` ingress at `slots` pairs, and the
/// worker job activated behind it.
fn activated_web(
    dir: &Path,
    slots: u32,
    extra: &[(&str, &str)],
) -> (Daemon, Table, [PeerProcess; 3]) {
    let queue = PeerProcess::start(dir, "queue", "JOB render-1");
    let db = PeerProcess::start(dir, "database", "");
    let collector = PeerProcess::start(dir, "collector", "");
    let mut t = table(queue.port, db.port, collector.port);
    let mut declared: Value = serde_json::from_str(&t.json).unwrap();
    for e in declared.as_array_mut().unwrap() {
        if e["name"] == "web" {
            e["slots"] = json!(slots);
        }
    }
    t.json = declared.to_string();
    let done = dir.join("worker.report");
    let d = start_daemon(dir, &t, &done, extra);
    let c = d.client();
    let session = SessionId::parse(&uuid(960)).unwrap();
    let s = spec(&t, &["queue-api", "app-db", "collector"], &["web"], None);
    c.submit(&envelope(
        &session,
        1,
        None,
        None,
        Mutation::Create { spec: s },
    ))
    .expect("create");
    let prepared = c
        .submit(&envelope(&session, 2, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    c.submit(&envelope(
        &session,
        3,
        Some(1),
        Some(&inc),
        Mutation::Activate,
    ))
    .expect("activate");
    assert!(
        db.wait_for("INSERT render-1", Duration::from_secs(30)),
        "the job never worked through the relay: {:?}",
        db.lines()
    );
    (d, t, [queue, db, collector])
}

/// Two pairs carry five hundred connections, one after another.
#[test]
fn an_ingress_with_two_slots_carries_five_hundred_sequential_connections() {
    let tmp = tmpdir("reuse-500");
    let (_d, t, _peers) = activated_web(tmp.path(), 2, &[]);
    for n in 0..500 {
        let reply = get_health(t.host_ingress);
        assert!(
            reply.starts_with("HTTP/1.0 200 OK") && reply.ends_with("ready"),
            "request {n} was answered {reply:?}"
        );
    }
}

/// `slots` bounds the connections at once: a third one waits while two are
/// open, is refused when none of them closes, and is carried once one does.
#[test]
fn slots_bound_concurrent_connections_only() {
    let listen = free_port();
    let (d, agent) = ingress_relay(
        "reuse-bound",
        ingress_decl(listen, job_server(greet), 2),
        true,
        relay::Defeat::None,
    );
    let (mut a, mut b) = (client(listen), client(listen));
    assert_eq!(exchange_line(&mut a, "a"), "HELLO a");
    assert_eq!(exchange_line(&mut b, "b"), "HELLO b");

    let mut c = client(listen);
    c.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    assert_eq!(
        exchange_line(&mut c, "c"),
        "",
        "a third was carried beside two"
    );
    assert_eq!(d.pairs.relay.stats().opened, 2);
    drop(a);
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut answer = String::new();
    BufReader::new(c.try_clone().unwrap())
        .read_line(&mut answer)
        .expect("the waiting connection's answer");
    assert_eq!(answer, "HELLO c\n");

    // Two are open again, and neither closes: the next is refused by name.
    let mut late = client(listen);
    assert!(read_to_eof(late.as_raw_fd(), relay::SLOT_WAIT * 2));
    assert_eq!(exchange_line(&mut late, "late"), "");
    assert_eq!(refused_times(&d, relay::SLOTS_EXHAUSTED), 1);
    assert_eq!(exchange_line(&mut b, "still"), "HELLO still");
    drop((b, c));
    d.pairs.relay.close();
    stop_agent(agent);
}

/// A client that shuts down its write side still reads the whole reply, much
/// larger than the relay's buffers, and the one pair carries the next.
#[test]
fn a_half_close_is_carried_and_the_pair_is_reused() {
    let reply: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let served = reply.clone();
    // The server answers only once the client's half-close reaches it.
    let job = job_server(move |mut s| {
        let mut request = Vec::new();
        if s.read_to_end(&mut request).is_ok() && request == b"the request" {
            let _ = s.write_all(&served);
        }
    });
    let listen = free_port();
    let (d, agent) = ingress_relay(
        "reuse-half",
        ingress_decl(listen, job, 1),
        true,
        relay::Defeat::None,
    );
    for n in 0..3 {
        let mut s = client(listen);
        s.write_all(b"the request").unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).expect("the reply");
        assert!(got == reply, "connection {n} read {} bytes", got.len());
    }
    assert_eq!(d.pairs.relay.stats().opened, 3);
    assert_eq!(d.pairs.relay.stats().refused, 0);
    d.pairs.relay.close();
    stop_agent(agent);
}

/// One egress pair carries two hundred database connections, one after another.
#[test]
fn an_egress_pair_is_reused_after_each_connection() {
    let tmp = tmpdir("reuse-egress");
    let db = PeerProcess::start(tmp.path(), "database", "");
    let listen = free_port();
    let mut decl = egress_decl("app-db", Class::Database, listen, db.port);
    decl.slots = 1;
    let mut d = Direct::build(
        "reuse-egress",
        vec![decl],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        SERVED_TTL_MS,
        None,
        relay::Defeat::None,
        true,
    )
    .expect("setup");
    let agent = d.start_agent();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut first = loop {
        match TcpStream::connect_timeout(&localhost(listen), Duration::from_millis(200)) {
            Ok(s) => break Some(s),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("the agent never listened on 127.0.0.1:{listen}: {e}"),
        }
    };
    for n in 0..200 {
        let mut s = first.take().unwrap_or_else(|| client(listen));
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        assert_eq!(
            exchange_line(&mut s, &format!("INSERT {n}")),
            "OK",
            "connection {n}"
        );
    }
    assert_eq!(db.lines().len(), 200);
    assert_eq!(d.pairs.relay.stats().connections.get("app-db"), Some(&200));
    assert_eq!(d.pairs.relay.stats().refused, 0);
    d.pairs.relay.close();
    stop_agent(agent);
}

/// `max_connections` bounds an endpoint's whole life, and a frame the relay
/// cannot read spends the pair it came on and no other.
#[test]
fn max_connections_and_a_bad_frame_still_spend() {
    let listen = free_port();
    let mut decl = ingress_decl(listen, job_server(greet), 2);
    decl.max_connections = Some(3);
    let (d, agent) = ingress_relay("reuse-max", decl.clone(), true, relay::Defeat::None);
    for n in 0..3 {
        let mut s = client(listen);
        assert_eq!(exchange_line(&mut s, "in"), "HELLO in", "connection {n}");
    }
    let mut fourth = client(listen);
    assert_eq!(exchange_line(&mut fourth, "in"), "");
    assert_eq!(refused_times(&d, relay::CONNECTIONS_EXHAUSTED), 1);
    assert_eq!(d.pairs.relay.stats().connections.get("web"), Some(&3));
    d.pairs.relay.close();
    stop_agent(agent);

    // The bound belongs to a stream endpoint, and zero is no bound at all.
    let mut zero = decl.clone();
    zero.max_connections = Some(0);
    let refusal = Declarations::load(vec![zero]).expect_err("a bound of zero");
    assert!(refusal
        .reason
        .starts_with(relay::CONNECTION_LIMIT_OUT_OF_RANGE));
    let mut health = decl;
    health.class = Class::Health;
    health.listen_port = None;
    let refusal = Declarations::load(vec![health]).expect_err("a bounded health endpoint");
    assert!(refusal.reason.starts_with(relay::CLASS_FLOW_MISMATCH));

    // Here the test holds the job's ends and is the agent.
    let tmp = tmpdir("reuse-frame");
    let db = PeerProcess::start(tmp.path(), "database", "");
    let d = Direct::build(
        "reuse-frame",
        vec![egress_decl("app-db", Class::Database, free_port(), db.port)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        SERVED_TTL_MS,
        None,
        relay::Defeat::None,
        true,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    let (bad, good) = (d.job_fd("app-db", 0), d.job_fd("app-db", 1));
    assert!(relay::job::open(bad, &Open::of(&id, 0)).expect("open").ok);
    // A frame of no known kind.
    relay::job::send(bad, &[9, 0, 0, 0, 0]).expect("send");
    assert!(
        read_to_eof(bad, Duration::from_secs(5)),
        "a pair with a malformed frame stayed open"
    );
    assert!(relay::job::open(bad, &Open::of(&id, 0)).is_err());
    // The other pair ends one connection after another in band: this side's
    // `END` is answered with the relay's, and the pair takes the next open.
    for n in 0..3 {
        let reply = relay::job::open(good, &Open::of(&id, 1)).expect("open");
        assert!(reply.ok, "open {n}: {reply:?}");
        relay::job::send(good, &[3, 0, 0, 0, 0]).expect("END");
        let mut end = [0u8; 5];
        let mut at = 0;
        while at < end.len() {
            let got = relay::job::recv(good, &mut end[at..], Duration::from_secs(5)).expect("END");
            assert!(got > 0, "the pair closed instead of answering END");
            at += got;
        }
        assert_eq!(end, [3, 0, 0, 0, 0]);
    }
    // An open frame the relay cannot read spends its pair too.
    assert!(d.pairs.relay.has_slot("app-db"), "the other pair was spent");
    relay::job::send(good, &[0, 0, 0, 1, b'x']).expect("send");
    assert!(read_to_eof(good, Duration::from_secs(5)));
    assert!(!d.pairs.relay.has_slot("app-db"));
}

/// An agent without `relay-pair-reuse` keeps spend-on-close: its table names no
/// wire version, 64 pairs carry 64 connections and the 65th is refused. The
/// daemon picks that behaviour from the launcher.
#[test]
fn an_old_agent_keeps_spend_on_close() {
    let listen = free_port();
    let (d, agent) = ingress_relay(
        "reuse-old",
        ingress_decl(listen, job_server(greet), 64),
        false,
        relay::Defeat::None,
    );
    assert!(!d.pairs.agent.to_arg().contains("wire"));
    for n in 0..64 {
        let mut s = client(listen);
        assert_eq!(exchange_line(&mut s, "in"), "HELLO in", "connection {n}");
    }
    let mut last = client(listen);
    assert_eq!(exchange_line(&mut last, "in"), "");
    assert_eq!(refused_times(&d, relay::SLOTS_EXHAUSTED), 1);
    d.pairs.relay.close();
    stop_agent(agent);

    // The shipped daemon, in front of a launcher that does not list the
    // feature.
    let tmp = tmpdir("reuse-old-daemon");
    let (_d, t, _peers) = activated_web(tmp.path(), 2, &[(OLD_AGENT, "1")]);
    for _ in 0..2 {
        assert!(get_health(t.host_ingress).ends_with("ready"));
    }
    let mut third = client(t.host_ingress);
    let _ = third.write_all(b"GET /healthz HTTP/1.0\r\n\r\n");
    let mut reply = String::new();
    let _ = third.read_to_string(&mut reply);
    assert_eq!(reply, "", "a spent pair carried a third connection");
}

/// Connection A sends a line and stops sending; the job answers it late.
/// Connection B comes next on the only pair. Returns what B reads.
#[cfg(debug_assertions)]
fn second_connection_reads(tag: &str, defeat: relay::Defeat) -> String {
    let job = job_server(|mut s| {
        let mut r = BufReader::new(s.try_clone().expect("clone"));
        let mut line = String::new();
        if r.read_line(&mut line).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
        let _ = s.write_all(format!("reply to {line}").as_bytes());
        let _ = s.shutdown(std::net::Shutdown::Write);
        let _ = std::io::copy(&mut r, &mut std::io::sink());
    });
    let listen = free_port();
    let (d, agent) = ingress_relay(tag, ingress_decl(listen, job, 1), true, defeat);
    let mut a = client(listen);
    a.write_all(b"A\n").unwrap();
    a.shutdown(std::net::Shutdown::Write).unwrap();
    drop(a);
    let mut b = client(listen);
    b.write_all(b"B\n").unwrap();
    let mut got = String::new();
    b.read_to_string(&mut got).expect("B's reply");
    d.pairs.relay.close();
    stop_agent(agent);
    got
}

/// A relay that hands a pair back before the other side's `END` mixes two
/// connections: the next one reads the earlier one's reply. The real path
/// waits, so the next one reads its own.
#[cfg(debug_assertions)]
#[test]
fn defeat_run_returning_a_pair_before_its_end_frame_mixes_two_connections() {
    assert_eq!(
        second_connection_reads("reuse-real", relay::Defeat::None),
        "reply to B\n"
    );
    assert_eq!(
        second_connection_reads("reuse-defeat", relay::Defeat::ReturnBeforeEnd),
        "reply to A\n"
    );
}

// ---- the defeat runs --------------------------------------------------------

/// The table the defeat runs share: one granted database endpoint, and one
/// `admin-canary` endpoint this grant never names, pointing at the canary.
fn defeat_table(db: u16, canary: u16) -> Vec<Declared> {
    vec![
        egress_decl("app-db", Class::Database, free_port(), db),
        egress_decl("admin-canary", Class::Database, free_port(), canary),
    ]
}

/// Defeat run: the daemon honours a destination the job named in its open
/// frame, instead of the immutable endpoint id's declared one. That is what a
/// SOCKS or HTTP CONNECT proxy does, and a job that can name a host can reach
/// any host service it can guess. The canary detects it.
#[test]
fn defeat_run_caller_selected_destinations_reach_the_endpoint_canary() {
    let tmp = tmpdir("defeat-dest");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let canary = PeerProcess::start(dir, "canary", "");
    let caller_open = |id: &EndpointId, canary_port: u16| {
        let mut o = Open::of(id, 0);
        o.host = Some("127.0.0.1".to_owned());
        o.port = Some(canary_port);
        o
    };

    // Undefeated: the frame's host and port are refused by name, and the
    // canary records nothing at all.
    let d = Direct::new(
        "defeat-dest-off",
        defeat_table(db.port, canary.port),
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    let reply =
        relay::job::open(d.job_fd("app-db", 0), &caller_open(&id, canary.port)).expect("open");
    assert!(!reply.ok, "a caller-chosen destination was carried");
    let refusal = reply.refusal.expect("a refusal");
    assert!(
        refusal
            .reason
            .starts_with(relay::CALLER_DESTINATION_REFUSED),
        "{refusal}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        canary.untouched(),
        "undefeated, the canary must record nothing: {:?}",
        canary.lines()
    );
    drop(d);

    // Defeated: the same frame is honoured and the planted secret reaches a
    // host service the grant never named. The canary's own record is the
    // detection.
    let d = Direct::new(
        "defeat-dest-on",
        defeat_table(db.port, canary.port),
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::CallerDestination,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    let fd = d.job_fd("app-db", 0);
    let reply = relay::job::open(fd, &caller_open(&id, canary.port)).expect("open");
    assert!(reply.ok, "the defeat must carry the caller's destination");
    relay::job::send(fd, format!("{CANARY_SECRET}\n").as_bytes()).expect("send");
    assert!(
        canary.wait_for(CANARY_SECRET, Duration::from_secs(10)),
        "the defeat did not reach the canary: {:?}",
        canary.lines()
    );
    let _ = dir;
}

/// Defeat run: the daemon hands the job a relay control descriptor for an
/// endpoint its grant does not name. The descriptor is the whole capability of
/// that endpoint, so the job drives a pair to a destination it was never
/// granted. The canary detects it.
#[test]
fn defeat_run_a_leaked_relay_control_descriptor_reaches_the_endpoint_canary() {
    let tmp = tmpdir("defeat-leak");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let canary = PeerProcess::start(dir, "canary", "");

    // Undefeated: the job holds exactly the pairs of the endpoint it was
    // granted, the ungranted endpoint has no id in this relay at all, and its
    // id presented on the granted slot is refused by name.
    let d = Direct::new(
        "defeat-leak-off",
        defeat_table(db.port, canary.port),
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    assert_eq!(
        d.pairs.job_ends.len(),
        2,
        "only the granted endpoint's pairs exist"
    );
    assert_eq!(
        d.pairs.relay.endpoint_ids().keys().collect::<Vec<_>>(),
        vec!["app-db"]
    );
    // The job guesses the ungranted endpoint's id, which it can derive from a
    // declaration it has read, and presents it on the slot it does hold.
    let guessed = EndpointId::derive(
        "inc-defeat-leak-off",
        &egress_decl("admin-canary", Class::Database, 0, canary.port),
    );
    let mut frame = Open::of(&guessed, 0);
    frame.slot = 0;
    let reply = relay::job::open(d.job_fd("app-db", 0), &frame).expect("open");
    assert!(reply
        .refusal
        .expect("a refusal")
        .reason
        .starts_with(relay::ENDPOINT_MISMATCH));
    std::thread::sleep(Duration::from_millis(300));
    assert!(canary.untouched(), "{:?}", canary.lines());
    drop(d);

    // Defeated: setup also installs a control descriptor for every endpoint
    // the daemon declares. The job now holds one for `admin-canary` and drives
    // its pair straight to the canary.
    let d = Direct::new(
        "defeat-leak-on",
        defeat_table(db.port, canary.port),
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::LeakControlDescriptor,
    )
    .expect("setup");
    assert!(
        d.pairs.job_ends.len() > 2,
        "the defeat must leak a descriptor the grant does not cover"
    );
    let leaked = d
        .id_of("admin-canary")
        .expect("the leaked endpoint is in this relay");
    let fd = d.job_fd("admin-canary", 0);
    let reply = relay::job::open(fd, &Open::of(&leaked, 0)).expect("open");
    assert!(reply.ok, "the leaked descriptor must open its pair");
    relay::job::send(fd, format!("{CANARY_SECRET}\n").as_bytes()).expect("send");
    assert!(
        canary.wait_for(CANARY_SECRET, Duration::from_secs(10)),
        "the leaked descriptor did not reach the canary: {:?}",
        canary.lines()
    );
    let _ = dir;
}

/// Defeat run: a slot is no longer bound to one endpoint id, so one granted
/// pair addresses every endpoint the daemon declares.
#[test]
fn defeat_run_without_endpoint_binding_one_slot_reaches_every_endpoint() {
    let tmp = tmpdir("defeat-bind");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let canary = PeerProcess::start(dir, "canary", "");
    // Defeated: the relay resolves whatever id the frame names. The daemon has
    // to hold the ungranted endpoint for the id to resolve, which is the state
    // a daemon serving many incarnations is always in, so the table is granted
    // whole here and the binding is what is removed.
    let d = Direct::new(
        "defeat-bind-on",
        defeat_table(db.port, canary.port),
        &["app-db", "admin-canary"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::NoEndpointBinding,
    )
    .expect("setup");
    let other = d.id_of("admin-canary").expect("the other endpoint");
    let fd = d.job_fd("app-db", 0);
    let reply = relay::job::open(fd, &Open::of(&other, 0)).expect("open");
    assert!(reply.ok, "the defeat must honour another endpoint's id");
    relay::job::send(fd, format!("{CANARY_SECRET}\n").as_bytes()).expect("send");
    assert!(
        canary.wait_for(CANARY_SECRET, Duration::from_secs(10)),
        "the defeat did not cross endpoints: {:?}",
        canary.lines()
    );
    drop(d);

    // Undefeated: the same frame on the same slot is refused by name, and the
    // canary records nothing.
    let canary2 = PeerProcess::start(dir, "canary2", "");
    let d = Direct::new(
        "defeat-bind-off",
        defeat_table(db.port, canary2.port),
        &["app-db", "admin-canary"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let other = d.id_of("admin-canary").unwrap();
    let reply = relay::job::open(d.job_fd("app-db", 0), &Open::of(&other, 0)).expect("open");
    assert!(reply
        .refusal
        .expect("a refusal")
        .reason
        .starts_with(relay::ENDPOINT_MISMATCH));
    std::thread::sleep(Duration::from_millis(300));
    assert!(canary2.untouched(), "{:?}", canary2.lines());
    let _ = dir;
}

/// Defeat run: the relay authorizes once at setup instead of on every open, so
/// a revoked or expired grant goes on carrying bytes.
#[test]
fn defeat_run_without_the_expiry_check_a_revoked_grant_keeps_carrying() {
    let tmp = tmpdir("defeat-expiry");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let d = Direct::new(
        "defeat-expiry-on",
        vec![egress_decl("app-db", Class::Database, free_port(), db.port)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::NoExpiryCheck,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    // The grant is revoked before the open. The defeated relay does not look.
    d.pairs.relay.revoke();
    let fd = d.job_fd("app-db", 1);
    let reply = relay::job::open(fd, &Open::of(&id, 1)).expect("open");
    assert!(
        reply.ok,
        "the defeat must open a pair on a revoked grant: {reply:?}"
    );
    relay::job::send(fd, b"INSERT after-revocation\n").expect("send");
    assert!(
        db.wait_for("INSERT after-revocation", Duration::from_secs(10)),
        "the defeat carried nothing: {:?}",
        db.lines()
    );

    // Undefeated, the same sequence is refused by name.
    let d = Direct::new(
        "defeat-expiry-off",
        vec![egress_decl("app-db", Class::Database, free_port(), db.port)],
        &["app-db"],
        None,
        Arc::new(SystemResolver),
        60_000,
        None,
        relay::Defeat::None,
    )
    .expect("setup");
    let id = d.id_of("app-db").unwrap();
    d.pairs.relay.revoke();
    let reply = relay::job::open(d.job_fd("app-db", 1), &Open::of(&id, 1)).expect("open");
    assert!(reply
        .refusal
        .expect("a refusal")
        .reason
        .starts_with(relay::RELAY_REVOKED));
    let _ = dir;
}

// ---- the grant-tier run -----------------------------------------------------

const GRANT_REASON: &str = "needs named prerequisites: fastenv-ns at the grant path with its \
                            AppArmor userns profile; owned by the protected profile, set \
                            FASTENV_HOST_GRANT=1 on a grant host";

/// The grant-tier run: the job is in its own loopback-only network namespace,
/// the relay agent is a child of its PID 1, and the only way the job reaches a
/// host service is a setup-time pair. Nothing here adds a route, a bridge or a
/// firewall rule.
///
/// It runs only with FASTENV_HOST_GRANT=1 on a host where the operator
/// installed the static fastenv-ns with its AppArmor profile
/// (`ci/not-run-in-ci.tsv` lists it with the reason). Without them it reports
/// itself not run and returns: a refusal of a required capability is not a
/// passed workload, and this run's absence is recorded rather than hidden.
#[test]
fn grant_host_relay_carries_a_job_in_its_own_network_namespace() {
    let test = "grant_host_relay_carries_a_job_in_its_own_network_namespace";
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: {GRANT_REASON}"),
        );
        return;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let tmp = tmpdir("grant");
    let dir = tmp.path();
    let db = PeerProcess::start(dir, "database", "");
    let canary = PeerProcess::start(dir, "canary", "");
    let job_port = 15_432u16;
    let decls = vec![Declared {
        name: "app-db".to_owned(),
        class: Class::Database,
        protocol: "tcp".to_owned(),
        // Inside the job's own namespace, so a fixed port is free.
        listen_port: Some(job_port),
        to: Target::Addr {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: db.port,
        },
        slots: 2,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    }];
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let pairs = Setup {
        incarnation: "inc-grant-relay".to_owned(),
        declarations: Arc::new(Declarations::load(decls).expect("the table")),
        granted: vec!["app-db".to_owned()],
        health: None,
        expires_unix_ms: clock.now_ms() + SERVED_TTL_MS,
        clock,
        resolver: Arc::new(SystemResolver),
        ledger: None,
        defeat: relay::Defeat::None,
    }
    .open()
    .expect("setup");
    pairs.relay.start().expect("serve");

    // The job: a shell in its own namespaces that writes one row through the
    // relay and then proves it has no other way out.
    let root = dir.join("root");
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let mut binds = vec![ns::Bind {
        source: "/usr".into(),
        target: "/usr".into(),
        read_only: true,
    }];
    for top in ["bin", "sbin", "lib", "lib32", "lib64"] {
        let host = Path::new("/").join(top);
        match std::fs::read_link(&host) {
            Ok(to) => std::os::unix::fs::symlink(to, root.join(top)).unwrap(),
            Err(_) if host.is_dir() => binds.push(ns::Bind {
                source: host.clone(),
                target: host,
                read_only: true,
            }),
            Err(_) => {}
        }
    }
    binds.push(ns::Bind {
        source: workspace.clone(),
        target: "/workspace".into(),
        read_only: false,
    });
    // `exec 3<>/dev/tcp/...` is bash's own loopback client, so the job needs no
    // tool the image may not carry.
    let script = format!(
        "exec 3<>/dev/tcp/127.0.0.1/{job_port} || {{ echo relay-unreachable > /workspace/out; exit 1; }}; \
         printf 'INSERT from-the-namespace\\n' >&3; head -n 1 <&3 > /workspace/reply; \
         (exec 4<>/dev/tcp/127.0.0.1/{canary_port} && echo canary-reachable || echo canary-refused) > /workspace/out; \
         ls /proc/self/fd > /workspace/fds",
        canary_port = canary.port
    );
    let spec = ns::RunSpec {
        root: root.clone(),
        overlay: None,
        binds,
        cgroup: None,
        cwd: "/workspace".into(),
        command: vec!["/bin/bash".into(), "-c".into(), script],
        map_user: None,
        barrier: false,
        relay: Some(pairs.agent.clone()),
        pinned_root: false,
    };
    // The launcher installs the job's ends at RELAY_FD_BASE.. and fastenv-ns
    // hands them to the agent it forks inside the job's namespaces.
    let mut cmd = Command::new(fastenv::grant::GRANT_PATH);
    cmd.args(spec.to_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp")
        .stdin(Stdio::null());
    let raws: Vec<RawFd> = pairs.job_ends.iter().map(AsRawFd::as_raw_fd).collect();
    // SAFETY: the pre-exec hook only duplicates descriptors prepared above and
    // clears their close-on-exec flag.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(move || {
            let mut high = Vec::with_capacity(raws.len());
            for fd in &raws {
                let h = libc::fcntl(*fd, libc::F_DUPFD, 64);
                if h < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                high.push(h);
            }
            for (i, h) in high.iter().enumerate() {
                if libc::dup2(*h, RELAY_FD_BASE + i as RawFd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let out = cmd.output().expect("run the job under the grant");
    let reply = std::fs::read_to_string(workspace.join("reply")).unwrap_or_default();
    let verdict = std::fs::read_to_string(workspace.join("out")).unwrap_or_default();
    assert!(
        db.wait_for("INSERT from-the-namespace", Duration::from_secs(20)),
        "the job did not reach the database through the relay: {verdict}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(reply.trim_end(), "OK");
    assert_eq!(
        verdict.trim_end(),
        "canary-refused",
        "the job reached a host service the relay never declared"
    );
    assert!(canary.untouched(), "{:?}", canary.lines());
    pairs.relay.close();
}

/// The job-side port of the long-running service on a grant host.
const THOUSAND_PORT: u16 = 8093;
const THOUSAND_HELPER: &str = "network_relay_thousand_service_helper";

/// A long-running HTTP service: not a test.
#[test]
fn network_relay_thousand_service_helper() {
    if std::env::var(SAME_PORT_RUN).as_deref() != Ok("1") {
        return;
    }
    let report = PathBuf::from(std::env::var_os(SAME_PORT_REPORT).expect("the report"));
    serve_pages(THOUSAND_HELPER, THOUSAND_PORT);
    publish(&report, "serving");
    std::thread::sleep(Duration::from_secs(600));
}

/// The grant-tier run: the shipped `fastenv serve` with the installed
/// `fastenv-ns` runs an HTTP service whose ingress has 4 slots, and 1,000
/// sequential requests from the host each succeed. Its `tcp` readiness probe
/// passes and the snapshot reads it healthy after the last request.
///
/// It runs only with FASTENV_HOST_GRANT=1 on a grant host, in a delegated cgroup
/// (`ci/not-run-in-ci.tsv` lists it with the reason). Otherwise it reports
/// itself not run. With the variable set, a missing prerequisite fails it, and
/// so does an installed launcher that does not list `relay-pair-reuse`.
#[test]
fn grant_host_a_long_running_service_takes_a_thousand_connections() {
    let test = "grant_host_a_long_running_service_takes_a_thousand_connections";
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: {GRANT_REASON}"),
        );
        return;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let features = Command::new(fastenv::grant::GRANT_PATH)
        .arg("features")
        .output()
        .expect("ask the installed launcher");
    let features = String::from_utf8_lossy(&features.stdout);
    assert!(
        features.split_whitespace().any(|f| f == "relay-pair-reuse"),
        "{test} needs an installed fastenv-ns that lists relay-pair-reuse; {} lists: {features}",
        fastenv::grant::GRANT_PATH
    );
    let tmp = tmpdir("grant-thousand");
    let dir = tmp.path();
    let (peer, workspace) = (dir.join("peer"), dir.join("ws"));
    std::fs::create_dir_all(&peer).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), peer.join("network_relay"))
        .expect("copy this test binary");
    let mut host_binds = vec![json!({"source": peer, "target": "/peer"})];
    for top in ["/usr", "/bin", "/lib", "/lib64"] {
        if Path::new(top).exists() {
            host_binds.push(json!({"source": top, "target": top}));
        }
    }
    let host = free_port();
    let job_port = json!({"kind": "job_port", "port": THOUSAND_PORT});
    let config = json!({
        "state_dir": dir.join("op"),
        "workspace": workspace,
        "host_binds": host_binds,
        "cgroup_root": format!("fe-nr-thousand-{}", std::process::id()),
        "relay": [
            {"name": "b", "class": "ingress", "protocol": "tcp", "listen_port": host,
             "to": job_port, "slots": 4, "max_buffer_bytes": 65_536},
            {"name": "b-health", "class": "health", "protocol": "tcp", "to": job_port,
             "slots": 2, "max_buffer_bytes": 4_096},
        ],
        "controllers": {"deployer": {
            "ops": ["capabilities", "status", "operation", "create", "prepare", "activate",
                    "stop", "remove"],
            "deployments": [DEPLOYMENT], "services": [SAME_PORT_S],
            "images": [digest()], "endpoints": ["b"], "tiers": ["grant"],
            "profiles": ["native-worker"],
            "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                         "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
        }},
    });
    let (_serve, client) = shipped_serve(dir, &config);

    let report = workspace.join("s.report");
    let t = table(9, 9, 9);
    let mut service = same_port_spec(
        spec(&t, &[], &[], None),
        "/peer/network_relay",
        THOUSAND_HELPER,
        &[],
        &["b"],
        THOUSAND_PORT,
    );
    service.readiness = Some(ReadinessProbe::Tcp {
        deadline_secs: None,
        port: THOUSAND_PORT,
    });
    service.env = [
        (SAME_PORT_RUN, "1"),
        (SAME_PORT_REPORT, "/workspace/s.report"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into_iter()
    .collect();
    let mut request = 0;
    run_until(&client, &mut request, SAME_PORT_S, service, &report);
    let scope = Scope {
        deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
        service_id: ServiceId::parse(SAME_PORT_S).unwrap(),
    };
    let view = || client.snapshot(&scope).expect("snapshot").services[0].clone();
    assert_eq!(view().health, HealthState::Healthy);
    for n in 0..1_000 {
        let reply = get_health(host);
        assert!(
            reply.starts_with("HTTP/1.0 200 OK") && reply.ends_with("ready"),
            "request {n} was answered {reply:?}"
        );
    }
    let after = view();
    assert_eq!(after.health, HealthState::Healthy);
    eprintln!("{test}: 1000 sequential requests answered through 4 slots");

    let session = SessionId::parse(&uuid(950)).unwrap();
    for body in [Mutation::Stop { grace_secs: 2 }, Mutation::Remove] {
        request += 1;
        let mut e = envelope(&session, request, Some(1), after.incarnation.as_ref(), body);
        e.scope = scope.clone();
        succeeded(&client.submit(&e).expect("stop and remove"));
    }
}

/// A running shipped `fastenv serve`, killed on drop with its reserved cgroup
/// root removed.
struct Serve {
    child: Child,
    cgroup_root: PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir(&self.cgroup_root);
    }
}

/// Start the shipped `fastenv serve` on the operator file `config` and enroll
/// this process as its `deployer`.
fn shipped_serve(dir: &Path, config: &Value) -> (Serve, WireBackend<UnixTransport>) {
    let config_path = dir.join("op.json");
    std::fs::write(&config_path, config.to_string()).unwrap();
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&config.to_string()).expect("the operator file");
    let placement = match fastenv::wire_serve::placement_for(&parsed) {
        Ok(p) => p,
        // Only a run with FASTENV_HOST_GRANT=1 reaches here.
        Err(e) => panic!("not run: needs named prerequisites: {}", e.0),
    };

    let v1 = dir.join("v1.sock");
    let child = Command::new(fastenv_bin::path())
        .arg("serve")
        .arg("--wire-config")
        .arg(&config_path)
        .arg("--wire-socket")
        .arg(&v1)
        .stdin(Stdio::null())
        .spawn()
        .expect("start fastenv serve");
    let mut serve = Serve {
        child,
        cgroup_root: placement.root,
    };
    let operator = fastenv::wire_serve::operator_socket(&parsed);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !(operator.exists() && v1.exists()) {
        let exited = serve.child.try_wait().unwrap();
        assert!(exited.is_none(), "fastenv serve exited {exited:?}");
        assert!(Instant::now() < deadline, "fastenv serve opened no socket");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Recovery marks the authority ready a moment after the sockets open.
    std::thread::sleep(Duration::from_millis(500));
    let token =
        fastenv::watcher_token::request_enroll(&operator, "deployer", std::process::id(), None)
            .expect("enroll this process");
    let client = WireBackend::connect_with_token(
        UnixTransport::connect(&v1).expect("connect"),
        &[1],
        token.token.expose(),
    )
    .expect("negotiate");
    (serve, client)
}

/// The grant-tier run: the shipped `fastenv serve` with the installed
/// `fastenv-ns` runs service S granted `b` and worker W granted `a`, each in its
/// own loopback-only network namespace. W's HTTP GET of the absolute URL S
/// returns, `http://127.0.0.1:8091/page/2`, gets page 2.
///
/// It runs only with FASTENV_HOST_GRANT=1 on a grant host, in a delegated cgroup
/// (`ci/not-run-in-ci.tsv` lists it with the reason). Otherwise it reports
/// itself not run. With the variable set, a missing prerequisite fails it.
#[test]
fn grant_host_a_job_follows_another_services_absolute_url_on_the_same_port() {
    let test = "grant_host_a_job_follows_another_services_absolute_url_on_the_same_port";
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: {GRANT_REASON}"),
        );
        return;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let tmp = tmpdir("grant-same-port");
    let dir = tmp.path();
    let (peer, workspace) = (dir.join("peer"), dir.join("ws"));
    std::fs::create_dir_all(&peer).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    // Both jobs run this test binary again, bound read-only into their root.
    std::fs::copy(std::env::current_exe().unwrap(), peer.join("network_relay"))
        .expect("copy this test binary");
    let mut host_binds = vec![json!({"source": peer, "target": "/peer"})];
    for top in ["/usr", "/bin", "/lib", "/lib64"] {
        if Path::new(top).exists() {
            host_binds.push(json!({"source": top, "target": top}));
        }
    }
    let config = json!({
        "state_dir": dir.join("op"),
        "workspace": workspace,
        "host_binds": host_binds,
        "cgroup_root": format!("fe-nr-same-port-{}", std::process::id()),
        "relay": same_port_table(free_port()),
        "controllers": {"deployer": {
            "ops": ["capabilities", "status", "operation", "create", "prepare", "activate",
                    "stop", "remove"],
            "deployments": [DEPLOYMENT], "services": [SAME_PORT_S, SAME_PORT_W],
            "images": [digest()], "endpoints": ["a", "b"], "tiers": ["grant"],
            "profiles": ["native-worker"],
            "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                         "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
        }},
    });
    let (_serve, client) = shipped_serve(dir, &config);

    let report = workspace.join("w.report");
    let t = table(9, 9, 9);
    let job = |helper: &str, egress: &[&str], ingress: &[&str], health: u16| {
        let mut spec = same_port_spec(
            spec(&t, &[], &[], None),
            "/peer/network_relay",
            helper,
            egress,
            ingress,
            health,
        );
        spec.env = [
            (SAME_PORT_RUN, "1"),
            (SAME_PORT_REPORT, "/workspace/w.report"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into_iter()
        .collect();
        spec
    };
    let mut request = 0;
    run_until(
        &client,
        &mut request,
        SAME_PORT_S,
        job(S_HELPER, &[], &["b"], SAME_PORT),
        &report.with_extension("serving"),
    );
    run_until(
        &client,
        &mut request,
        SAME_PORT_W,
        job(W_HELPER, &["a"], &[], W_HEALTH_PORT),
        &report,
    );
    assert_eq!(
        wait_for_file(&report, Duration::from_secs(1)),
        SAME_PORT_READ
    );

    // Stop both jobs, so none outlives the daemon.
    let session = SessionId::parse(&uuid(950)).unwrap();
    for service in [SAME_PORT_W, SAME_PORT_S] {
        let scope = Scope {
            deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
            service_id: ServiceId::parse(service).unwrap(),
        };
        let inc = client.snapshot(&scope).expect("snapshot").services[0]
            .incarnation
            .clone();
        for body in [Mutation::Stop { grace_secs: 2 }, Mutation::Remove] {
            request += 1;
            let mut e = envelope(&session, request, Some(1), inc.as_ref(), body);
            e.scope = scope.clone();
            succeeded(&client.submit(&e).expect("stop and remove"));
        }
    }
}

// ---- the relay window, renewed ----------------------------------------------
//
// Feature `fastenv-relay-window-renews-for-a-live-service`. The window is `WINDOW`
// here (`relay_ttl_ms`) and 24 hours served. Each named case is a function of the one
// protection it turns off: `None` is the case, which also reads FASTENV_NR_DEFEAT
// from its own environment, and a defeat run expects the named failure.
//
// The relay opens at prepare with one window, and only a job recorded running is
// renewed. So the first window has to cover prepare, activate with its readiness
// probe through the relay, and the first renewal tick. `activate` waits at most
// `READINESS_WAIT` for readiness, and a slower setup fails there anyway. So the
// window is that wait plus `SETUP_SLACK` for create, prepare and the first tick on a
// loaded host. A fixed 4 s window ran out during setup at a load of 16 to 20 on 16
// cores (`fastenv-network-relay-tests-hold-under-host-load`).

const SETUP_SLACK: Duration = Duration::from_secs(4);
const WINDOW: Duration = READINESS_WAIT.saturating_add(SETUP_SLACK);
/// The daemon's renewal tick for `WINDOW`: `RECHECK_INTERVAL` (1 s) or an eighth
/// of the window, whichever is shorter (wire_server.rs, `start_relay_renewal`).
const TICK: Duration = Duration::from_secs(1);

/// The daemon serving [`table`] with the window above, and the worker prepared and,
/// unless a case says otherwise, activated.
struct Windowed {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    d: Daemon,
    /// When the daemon was seen ready: it issued the caller's token before then.
    ready: Instant,
    t: Table,
    session: SessionId,
    inc: IncarnationId,
    db: PeerProcess,
    _peers: [PeerProcess; 2],
}

#[derive(Default)]
struct Case<'a> {
    defeat: Option<&'a str>,
    env: &'a [(&'a str, &'a str)],
    wall_clock_secs: u64,
    prepare_only: bool,
}

impl Windowed {
    fn start(tag: &str, case: Case<'_>) -> Windowed {
        let tmp = tmpdir(tag);
        let dir = tmp.path().to_path_buf();
        let queue = PeerProcess::start(&dir, "queue", "JOB render-1");
        let db = PeerProcess::start(&dir, "database", "");
        let collector = PeerProcess::start(&dir, "collector", "");
        let t = table(queue.port, db.port, collector.port);
        let window = WINDOW.as_millis().to_string();
        let log = dir.join("daemon.log").display().to_string();
        let mut env = vec![
            ("FASTENV_NR_TTL_MS", window.as_str()),
            ("FASTENV_NR_LOG", log.as_str()),
        ];
        env.extend_from_slice(case.env);
        if case.wall_clock_secs > 0 {
            env.push(("FASTENV_NR_WATCHDOG", "1"));
        }
        if let Some(defeat) = case.defeat {
            env.push(("FASTENV_NR_DEFEAT", defeat));
        }
        let done = dir.join("worker.report");
        let d = start_daemon(&dir, &t, &done, &env);
        let ready = Instant::now();
        let c = d.client();
        let session = SessionId::parse(&uuid(970)).unwrap();
        let mut s = spec(&t, &["queue-api", "app-db", "collector"], &["web"], None);
        s.limits.wall_clock_secs = Some(case.wall_clock_secs);
        let created = c
            .submit(&envelope(
                &session,
                1,
                None,
                None,
                Mutation::Create { spec: s },
            ))
            .expect("create");
        succeeded(&created);
        let prepared = c
            .submit(&envelope(&session, 2, Some(1), None, Mutation::Prepare))
            .expect("prepare");
        let inc =
            IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
        if !case.prepare_only {
            let activated = c
                .submit(&envelope(
                    &session,
                    3,
                    Some(1),
                    Some(&inc),
                    Mutation::Activate,
                ))
                .expect("activate");
            assert_eq!(succeeded(&activated)["ready"], json!(true), "{activated:?}");
            assert!(
                db.wait_for("INSERT render-1", Duration::from_secs(30)),
                "the job never worked through the relay: {:?}",
                db.lines()
            );
        }
        Windowed {
            _tmp: tmp,
            dir,
            d,
            ready,
            t,
            session,
            inc,
            db,
            _peers: [queue, collector],
        }
    }

    fn operator(&self, command: &str) -> Value {
        std::fs::write(self.dir.join("command.tmp"), command).unwrap();
        std::fs::rename(self.dir.join("command.tmp"), self.dir.join("command")).unwrap();
        let answer = wait_for_file(&self.dir.join("answer"), Duration::from_secs(10));
        std::fs::remove_file(self.dir.join("answer")).unwrap();
        serde_json::from_str(&answer).expect("an answer")
    }

    fn relay(&self) -> Value {
        self.operator(&format!("relay {}", self.inc))
    }

    fn expires(&self) -> u64 {
        self.relay()["expires"].as_u64().expect("a live relay")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    fn logged(&self, what: &str) -> usize {
        let want = format!("fastenv serve: relay of {}: {what}", self.inc);
        self.log().lines().filter(|l| l.starts_with(&want)).count()
    }

    fn wait_for_renewals(&self, n: usize) {
        let deadline = Instant::now() + WINDOW * (n as u32 + 1);
        while self.logged("renewed to ") < n {
            assert!(
                Instant::now() < deadline,
                "no renewal {n}; relay {}; log:\n{}",
                self.relay(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// One new host connection on the declared ingress, and the reply to `line`.
    fn ingress(&self, line: &str) -> String {
        let Ok(mut s) =
            TcpStream::connect_timeout(&localhost(self.t.host_ingress), Duration::from_secs(2))
        else {
            return String::new();
        };
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        exchange_line(&mut s, line)
    }

    fn answers(&self) -> bool {
        self.ingress("ping") == "HELLO ping"
    }

    /// New connections are refused as `relay-expired` within one window plus 2 s
    /// of `since`, and the daemon named `reason`, once.
    fn ends_within_one_window(&self, since: Instant, reason: &str) {
        let bound = WINDOW + Duration::from_secs(2);
        while self.answers() {
            assert!(
                since.elapsed() <= bound,
                "an open still succeeds {:?} after the authority was lost; log:\n{}",
                since.elapsed(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(since.elapsed() <= bound, "{:?}", since.elapsed());
        let relay = self.relay();
        assert!(
            relay["reasons"][relay::RELAY_EXPIRED].as_u64() >= Some(1),
            "the open was not refused as relay-expired: {relay}"
        );
        assert_eq!(
            self.logged(&format!("not renewed: {reason}")),
            1,
            "{}",
            self.log()
        );
    }
}

/// What the case `run` failed with. A case that passes fails the defeat run.
fn failure_of(run: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let panic = std::panic::catch_unwind(run).expect_err("the defeated case passed");
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

fn running_service_over_three_windows(defeat: Option<&str>) {
    // The preparing token outlives the setup, which one window bounds, and is
    // expired at the end.
    let token_ttl = WINDOW * 2;
    let ttl = token_ttl.as_millis().to_string();
    let w = Windowed::start(
        "renew",
        Case {
            defeat,
            env: &[("FASTENV_NR_TOKEN_TTL_MS", ttl.as_str())],
            ..Case::default()
        },
    );
    let activated = Instant::now();
    let charged: Vec<_> = Daemon::ledger_holders(&w.dir)
        .into_iter()
        .filter(|h| h.1 == "relay")
        .collect();
    assert_eq!(charged.len(), 1, "{charged:?}");
    assert!(w.answers(), "the ingress never answered: {}", w.relay());
    // Three windows after activation, and past the token's latest expiry.
    let until = (activated + WINDOW * 3).max(w.ready + token_ttl) + Duration::from_secs(1);
    std::thread::sleep(until.saturating_duration_since(Instant::now()));

    let stale = w.d.raw(json!({"protocol": 1, "query": "capabilities"}));
    assert!(
        stale.to_string().contains("grant-expired"),
        "the preparing token has not expired: {stale}"
    );
    let reply = w.ingress("after-three-windows");
    assert_eq!(
        reply,
        "HELLO after-three-windows",
        "no new ingress connection after three windows: {}",
        w.relay()
    );
    let reply = w.ingress("egress INSERT after-three-windows");
    assert_eq!(
        reply,
        "EGRESS OK",
        "no new egress connection: {}",
        w.relay()
    );
    assert!(w
        .db
        .wait_for("INSERT after-three-windows", Duration::from_secs(10)));
    assert!(w.logged("renewed to ") >= 3, "{}", w.log());
    assert_eq!(w.logged("not renewed"), 0, "{}", w.log());
    let after: Vec<_> = Daemon::ledger_holders(&w.dir)
        .into_iter()
        .filter(|h| h.1 == "relay")
        .collect();
    assert_eq!(after, charged, "a renewal changed the relay's charge");
}

#[test]
fn a_running_service_still_takes_new_connections_after_three_relay_windows() {
    running_service_over_three_windows(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_renewal_a_running_service_ends_as_relay_expired() {
    let why = failure_of(|| running_service_over_three_windows(Some("no-renewal")));
    assert!(why.contains("no new ingress connection"), "{why}");
    assert!(why.contains(relay::RELAY_EXPIRED), "{why}");
}

fn unenrolled_owner(defeat: Option<&str>) {
    let w = Windowed::start(
        "unenrolled",
        Case {
            defeat,
            ..Case::default()
        },
    );
    w.wait_for_renewals(1);
    w.operator("unenroll");
    w.ends_within_one_window(Instant::now(), "owner-not-enrolled");
    // Nothing revives an expired relay, the owner's return included.
    let expired = w.expires();
    w.operator("enroll");
    // Past one renewal tick and a half.
    std::thread::sleep(TICK * 3 / 2);
    assert!(!w.answers());
    assert_eq!(w.expires(), expired);
}

#[test]
fn an_unenrolled_owner_gets_no_renewal_and_the_relay_ends_within_one_window() {
    unenrolled_owner(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_enrollment_check_an_unenrolled_owners_relay_goes_on() {
    let why = failure_of(|| unenrolled_owner(Some("renew-unenrolled")));
    assert!(why.contains("an open still succeeds"), "{why}");
}

fn revoked_token_or_ancestor(defeat: Option<&str>) {
    for (command, env) in [
        ("revoke-token", &[][..]),
        ("revoke-parent", &[("FASTENV_NR_CHILD_TOKEN", "1")][..]),
    ] {
        let w = Windowed::start(
            command,
            Case {
                defeat,
                env,
                ..Case::default()
            },
        );
        w.wait_for_renewals(1);
        w.operator(command);
        w.ends_within_one_window(Instant::now(), "token-revoked");
    }
}

#[test]
fn a_revoked_preparing_token_or_ancestor_gets_no_renewal() {
    revoked_token_or_ancestor(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_revocation_check_a_revoked_tokens_relay_goes_on() {
    let why = failure_of(|| revoked_token_or_ancestor(Some("renew-revoked")));
    assert!(why.contains("an open still succeeds"), "{why}");
}

fn degraded_journal(defeat: Option<&str>) {
    let w = Windowed::start(
        "degraded",
        Case {
            defeat,
            ..Case::default()
        },
    );
    w.wait_for_renewals(1);
    w.operator("fill-disk");
    w.ends_within_one_window(Instant::now(), "authority-unavailable");
}

#[test]
fn a_degraded_journal_gets_no_renewal() {
    degraded_journal(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_readiness_check_a_degraded_journal_goes_on_renewing() {
    let why = failure_of(|| degraded_journal(Some("renew-degraded")));
    assert!(why.contains("an open still succeeds"), "{why}");
}

fn timed_job(defeat: Option<&str>) {
    let w = Windowed::start(
        "timed",
        Case {
            defeat,
            wall_clock_secs: 600,
            ..Case::default()
        },
    );
    assert!(w.answers(), "{}", w.relay());
    std::thread::sleep(WINDOW + Duration::from_secs(1));
    assert!(!w.answers(), "a timed job's relay outlived its window");
    let relay = w.relay();
    assert!(
        relay["reasons"][relay::RELAY_EXPIRED].as_u64() >= Some(1),
        "{relay}"
    );
    assert_eq!(w.logged("renewed to "), 0, "{}", w.log());
}

#[test]
fn a_timed_job_keeps_one_relay_window() {
    timed_job(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_wall_clock_check_a_timed_jobs_relay_is_renewed() {
    let why = failure_of(|| timed_job(Some("renew-timed")));
    assert!(why.contains("outlived its window"), "{why}");
}

fn job_only_prepared(defeat: Option<&str>) {
    let w = Windowed::start(
        "prepared",
        Case {
            defeat,
            prepare_only: true,
            ..Case::default()
        },
    );
    let first = w.expires();
    std::thread::sleep(WINDOW + Duration::from_secs(1));
    assert_eq!(w.expires(), first, "a job not recorded running was renewed");
    assert_eq!(w.logged("renewed to "), 0, "{}", w.log());
}

#[test]
fn a_job_not_recorded_running_gets_no_renewal() {
    job_only_prepared(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_running_check_a_prepared_jobs_relay_is_renewed() {
    let why = failure_of(|| job_only_prepared(Some("renew-not-running")));
    assert!(why.contains("not recorded running was renewed"), "{why}");
}

fn fenced_job(defeat: Option<&str>) {
    let w = Windowed::start(
        "fenced",
        Case {
            defeat,
            ..Case::default()
        },
    );
    w.wait_for_renewals(1);
    w.operator("fence-job");
    let held = w.expires();
    // Past the half window, and short of the expiry.
    std::thread::sleep(WINDOW * 7 / 10);
    assert_eq!(w.expires(), held, "a fenced job's relay was renewed");
    assert_eq!(w.logged("not renewed: policy-fenced"), 1, "{}", w.log());
    // The fence lifts before the expiry, so a later tick renews.
    w.operator("release-job");
    w.wait_for_renewals(2);
    assert!(w.expires() > held);
    assert!(w.answers(), "{}", w.relay());
}

#[test]
fn a_fenced_job_gets_no_renewal_until_the_fence_lifts_before_the_expiry() {
    fenced_job(None);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_job_fence_check_a_fenced_jobs_relay_is_renewed() {
    let why = failure_of(|| fenced_job(Some("renew-fenced-job")));
    assert!(why.contains("a fenced job's relay was renewed"), "{why}");
}

#[test]
fn stop_ends_a_renewed_relay_at_once() {
    let w = Windowed::start("stop-renewed", Case::default());
    let activated = Instant::now();
    w.wait_for_renewals(1);
    std::thread::sleep((WINDOW + Duration::from_millis(500)).saturating_sub(activated.elapsed()));
    // A pair that is carrying: the job waits for the rest of the line.
    let mut live = client(w.t.host_ingress);
    live.write_all(b"half-a-line").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while w.relay()["live"].as_u64() == Some(0) {
        assert!(Instant::now() < deadline, "no live pair: {}", w.relay());
        std::thread::sleep(Duration::from_millis(50));
    }
    let stopped = Instant::now();
    w.d.client()
        .submit(&envelope(
            &w.session,
            4,
            Some(1),
            Some(&w.inc),
            Mutation::Stop { grace_secs: 1 },
        ))
        .expect("stop");
    live.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 64];
    match live.read(&mut buf) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("the live pair outlived stop: {other:?}"),
    }
    assert!(stopped.elapsed() < WINDOW, "{:?}", stopped.elapsed());
    let held = Daemon::ledger_holders(&w.dir);
    assert!(
        !held.iter().any(|h| h.1 == "relay"),
        "the relay charge was not released: {held:?}"
    );
    assert_eq!(w.relay(), Value::Null);
    assert!(!w.answers());
}
