// wire_exec.rs — `exec` on the version 1 lifecycle server, driven end to end
// over a real unix socket by the real client (feature
// `fastenv-native-server-exec`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Operation states", and "exec, as
//     implemented")
//   - docs/technical/runtime-architecture/04-fastenv-service.md (`exec` is not
//     idempotent: an uncertain one is never re-executed)
//
// Two tiers run here.
//
// The fixture tier is the same as wire_replace.rs: the daemon is a separate
// process, the socket carries SO_PASSCRED, every line presents a signed job
// token, the journal is fsynced, the barrier is a real pipe and the service is
// a real `/bin/sh` that execs `sleep`. cgroup v2 delegation is the one fixture
// (`wire_server::fixture`). The effect an exec has is a line its command
// appends to a marker file, so a test counts how often the command ran.
//
// The grant tier starts a throwaway server in this process with the fastenv-ns
// named by FASTENV_THROWAWAY_NS (or built from this workspace), through the
// native conformance harness and its fault control: a death is the journal's
// own crash fault inside the server, a restart opens a new server on the same
// root, and the effect counted is each launch at the launcher boundary. Where
// the host does not allow a throwaway server, each grant-tier test prints
// `not run:` with the refusal. Advisory developer-host evidence, never
// protected-tier proof.
//
// The defeat run, at the end of this file:
//   - `defeat_run_without_durable_request_verification_a_retried_exec_runs_twice`
//     turns off the journal's request record. The same request ID sent twice
//     then runs the command twice. With it on, the retry is answered from the
//     record and the command runs once.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Credentials, DeploymentId, Envelope, Generation, ImageRef,
    IncarnationId, Limits, Mutation, NetworkSpec, Operation, OperationState, RequestId, Scope,
    ServiceId, ServiceSpec, SessionId, UnixTransport, WireBackend, PROTOCOL_VERSION,
};
use fastenv::conformance::native::{NativeHarness, NativeOptions};
use fastenv::conformance::{run_profile, FaultControl, Outcome, Workload};
use fastenv::journal::{fresh_uuid, Fault, Point};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;
use fastenv::wire_server::{self, fixture, CrashPoint, CRASH_EXIT};
use serde_json::{json, Value};

const PRINCIPAL: &str = "caller";
const JOB: &str = "job-wire-exec";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "render";

fn digest() -> String {
    format!("sha256:{}", "e".repeat(64))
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
            "exec",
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
        delegate: false,
    }
}

/// The long-lived service the incarnation runs.
fn spec() -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()],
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

/// An exec whose command appends one line to `marker` and exits `code`.
fn exec_marking(marker: &Path, code: i32) -> Mutation {
    Mutation::Exec {
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo ran >> {}; exit {code}", marker.display()),
        ],
        limits: Limits::default(),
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

fn lines(p: &Path) -> usize {
    std::fs::read_to_string(p)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn wait_lines(p: &Path, n: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(10);
    while lines(p) < n && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    lines(p)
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
            .prefix(&format!("fe-exec-{tag}-"))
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

    fn marker(&self, tag: &str) -> PathBuf {
        self.job.join(format!("exec-{tag}"))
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
            "wire_exec_daemon_helper",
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
            cgroups: self.dir.join("host"),
        }
    }
}

struct Daemon {
    child: Child,
    token: String,
    sock: PathBuf,
    cgroups: PathBuf,
}

impl Daemon {
    fn client(&self) -> WireBackend<UnixTransport> {
        let t = UnixTransport::connect(&self.sock).expect("connect to the daemon");
        WireBackend::connect_with_token(t, &[1], &self.token).expect("negotiate version 1")
    }

    /// Write one request line and close the connection without reading the
    /// reply: the reply is lost on the way back.
    fn send_and_hang_up(&self, e: &Envelope) {
        let mut v = serde_json::to_value(e).unwrap();
        v["token"] = Value::String(self.token.clone());
        let mut s = UnixStream::connect(&self.sock).expect("connect to the daemon");
        let mut line = v.to_string();
        line.push('\n');
        s.write_all(line.as_bytes()).unwrap();
        s.flush().unwrap();
        drop(s);
    }

    /// The PIDs the fixture cgroup of `inc` lists.
    fn cgroup_procs(&self, inc: &IncarnationId) -> Vec<u32> {
        let mut out = vec![];
        for e in walk(&self.cgroups) {
            if e.file_name().is_some_and(|n| n == "cgroup.procs")
                && e.parent()
                    .and_then(Path::file_name)
                    .is_some_and(|n| n.to_string_lossy() == format!("inc-{inc}"))
            {
                out.extend(
                    std::fs::read_to_string(&e)
                        .unwrap_or_default()
                        .split_whitespace()
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
        }
        out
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

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let Ok(it) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in it.filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Create the service at generation 1, prepare and activate it. Returns the
/// running incarnation.
fn running(c: &WireBackend<UnixTransport>, first: u64) -> IncarnationId {
    let s = session();
    let created = c
        .submit(&envelope(
            &s,
            first,
            None,
            None,
            Mutation::Create { spec: spec() },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    let prepared = c
        .submit(&envelope(&s, first + 1, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = c
        .submit(&envelope(
            &s,
            first + 2,
            Some(1),
            Some(&inc),
            Mutation::Activate,
        ))
        .expect("activate");
    succeeded(&activated);
    inc
}

fn stop(c: &WireBackend<UnixTransport>, request: u64, inc: &IncarnationId) {
    let _ = c.submit(&envelope(
        &session(),
        request,
        None,
        Some(inc),
        Mutation::Stop { grace_secs: 1 },
    ));
}

// ---- the daemon, re-executed from this binary --------------------------------

/// The daemon. It runs only when a test starts this binary again with
/// FASTENV_WIRE_DAEMON=1, and it never returns.
#[test]
fn wire_exec_daemon_helper() {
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
            Ok("no-durable-request") => wire_server::Defeat::NoDurableRequest,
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

// ---- exec at the fixture tier ----------------------------------------------------

/// `exec` is served and advertised. It runs its command once in the running
/// incarnation and reports the command's own exit code. An argv the server
/// cannot run as asked, a limit it would not enforce, and an incarnation that
/// is not running are each refused by field and run nothing.
#[test]
fn exec_is_advertised_runs_once_and_reports_the_commands_exit() {
    let f = Fixture::new("once");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let caps = c.capabilities().unwrap();
    assert!(
        caps.operations.iter().any(|o| o == "exec"),
        "exec is served, so it is advertised: {:?}",
        caps.operations
    );
    let inc = running(&c, 10);
    let m = f.marker("once");
    let done = c
        .submit(&envelope(
            &session(),
            20,
            Some(1),
            Some(&inc),
            exec_marking(&m, 3),
        ))
        .expect("exec");
    let r = succeeded(&done);
    assert_eq!(r["exit"], json!(3), "{r}");
    assert_eq!(r["incarnation"], json!(inc.to_string()), "{r}");
    assert_eq!(lines(&m), 1, "the command did not run exactly once");

    // An empty argv, a NUL byte, and a limit of the exec's own are refused by
    // field before any effect.
    let refused = |request: u64, body: Mutation| match c.submit(&envelope(
        &session(),
        request,
        Some(1),
        Some(&inc),
        body,
    )) {
        Err(BackendError::Refused(r)) => r,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let r = refused(
        21,
        Mutation::Exec {
            command: vec![],
            limits: Limits::default(),
        },
    );
    assert_eq!(r.field, "command", "{r:?}");
    let r = refused(
        22,
        Mutation::Exec {
            command: vec!["/bin/sh".into(), "-c".into(), "a\0b".into()],
            limits: Limits::default(),
        },
    );
    assert_eq!(r.field, "command", "{r:?}");
    let mut limited = exec_marking(&m, 0);
    if let Mutation::Exec { limits, .. } = &mut limited {
        limits.wall_clock_secs = Some(5);
    }
    let r = refused(23, limited);
    assert_eq!(r.field, "limits", "{r:?}");
    assert_eq!(
        r.missing_capability.as_deref(),
        Some("exec-limits"),
        "{r:?}"
    );
    assert_eq!(lines(&m), 1, "a refused exec ran its command");

    // Once the incarnation is stopped, an exec on it is refused and runs nothing.
    stop(&c, 30, &inc);
    let r = refused(31, exec_marking(&m, 0));
    assert_eq!(r.field, "incarnation", "{r:?}");
    assert_eq!(lines(&m), 1, "an exec on a stopped incarnation ran");
    drop(c);
    d.kill();
}

/// The command runs inside the incarnation's own cgroup, so the incarnation's
/// limits bind it, and `stop` ends a command that is still running.
#[test]
fn an_exec_runs_in_the_incarnations_cgroup_and_stop_ends_it() {
    let f = Fixture::new("cg");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let inc = running(&c, 10);
    let pidfile = f.marker("pid");
    let long = Mutation::Exec {
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo $$ > {}; exec sleep 300", pidfile.display()),
        ],
        limits: Limits::default(),
    };
    let e = envelope(&session(), 20, Some(1), Some(&inc), long);
    let runner = {
        let c2 = d.client();
        std::thread::spawn(move || c2.submit(&e))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Some(p) = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break p;
        }
        assert!(Instant::now() < deadline, "the exec never started");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        d.cgroup_procs(&inc).contains(&pid),
        "the exec {pid} is not in inc-{inc}: {:?}",
        d.cgroup_procs(&inc)
    );
    stop(&c, 30, &inc);
    let done = runner
        .join()
        .unwrap()
        .expect("the exec is answered once stop ends it");
    assert!(
        !matches!(done.state, OperationState::Pending),
        "the exec is still pending: {done:?}"
    );
    assert!(
        !fastenv::recovery::observe_proc(Path::new("/proc"), pid)
            .map(|o| o.is_some())
            .unwrap_or(false),
        "stop left the exec running"
    );
    drop(c);
    d.kill();
}

/// A retried exec with the same request ID returns the first result from the
/// journal and runs nothing.
#[test]
fn a_retried_exec_with_the_same_request_id_returns_the_first_result() {
    let f = Fixture::new("retry");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let inc = running(&c, 10);
    let m = f.marker("retry");
    let e = envelope(&session(), 20, Some(1), Some(&inc), exec_marking(&m, 4));
    let first = c.submit(&e).expect("exec");
    assert_eq!(succeeded(&first)["exit"], json!(4));
    let again = c.submit(&e).expect("the retry is answered");
    assert_eq!(again, first, "the retry did not return the stored result");
    assert_eq!(
        c.operation(&e.session, &e.request).unwrap(),
        first,
        "operation() disagrees with the stored result"
    );
    assert_eq!(lines(&m), 1, "the retry ran the command again");
    stop(&c, 30, &inc);
    drop(c);
    d.kill();
}

/// A reply lost on the way back never runs the command again: the retry is
/// answered from the journal.
#[test]
fn a_lost_exec_reply_is_answered_from_the_journal_and_never_runs_again() {
    let f = Fixture::new("lost");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let inc = running(&c, 10);
    let m = f.marker("lost");
    let e = envelope(&session(), 20, Some(1), Some(&inc), exec_marking(&m, 5));
    d.send_and_hang_up(&e);
    assert_eq!(wait_lines(&m, 1), 1, "the exec never ran");
    // The result is journaled once the command ends. Until then the record is pending.
    let deadline = Instant::now() + Duration::from_secs(10);
    let retry = loop {
        let op = c.submit(&e).expect("the retry is answered");
        if !matches!(op.state, OperationState::Pending) || Instant::now() > deadline {
            break op;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(succeeded(&retry)["exit"], json!(5), "{retry:?}");
    assert_eq!(lines(&m), 1, "the retry ran the command again");
    stop(&c, 30, &inc);
    drop(c);
    d.kill();
}

/// A changed body under the same request ID is refused by name, and the changed
/// command never runs.
#[test]
fn a_changed_exec_body_under_the_same_request_id_is_refused() {
    let f = Fixture::new("chg");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let inc = running(&c, 10);
    let m = f.marker("chg");
    let other = f.marker("chg-other");
    let e = envelope(&session(), 20, Some(1), Some(&inc), exec_marking(&m, 0));
    let first = c.submit(&e).expect("exec");
    succeeded(&first);
    let mut changed = e.clone();
    changed.body = exec_marking(&other, 0);
    match c.submit(&changed) {
        Err(BackendError::Refused(r)) => assert_eq!(r.field, "request", "{r:?}"),
        other => panic!("a changed body was not refused: {other:?}"),
    }
    assert_eq!(lines(&m), 1);
    assert_eq!(lines(&other), 0, "the changed command ran");
    assert_eq!(c.operation(&e.session, &e.request).unwrap(), first);
    stop(&c, 30, &inc);
    drop(c);
    d.kill();
}

/// A daemon that dies after the command ran and before its result is durable
/// leaves the exec `unknown` at restart. Every retry is answered `unknown`, and
/// the command never runs again.
#[test]
fn a_restart_mid_exec_reports_unknown_and_never_runs_the_command_again() {
    let f = Fixture::new("unk");
    let d = f.daemon(
        "token",
        &[
            ("FASTENV_WIRE_CRASH_AT", "before-result"),
            ("FASTENV_WIRE_CRASH_OP", "exec"),
        ],
    );
    let c = d.client();
    let inc = running(&c, 10);
    let m = f.marker("unk");
    let e = envelope(&session(), 20, Some(1), Some(&inc), exec_marking(&m, 0));
    let died = c.submit(&e);
    assert!(
        !matches!(&died, Ok(op) if op.is_succeeded())
            && !matches!(died, Err(BackendError::Refused(_))),
        "the daemon should have died: {died:?}"
    );
    drop(c);
    assert_eq!(d.wait_for_crash(), CRASH_EXIT);
    assert_eq!(lines(&m), 1, "the command did not run before the death");

    for round in 0..2 {
        let d = f.daemon(&format!("token-{round}"), &[]);
        let c = d.client();
        let again = c.submit(&e).expect("the retry is answered");
        assert!(again.is_unknown(), "round {round}: {again:?}");
        assert_eq!(
            c.operation(&e.session, &e.request).unwrap(),
            again,
            "round {round}"
        );
        assert_eq!(lines(&m), 1, "round {round}: the command ran again");
        drop(c);
        d.kill();
    }
}

// ---- exec at the grant tier ---------------------------------------------------------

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

fn native(what: &str) -> Option<NativeHarness> {
    let opts = NativeOptions {
        server: Options {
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
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    };
    match NativeHarness::start_with_faults(&opts) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: {what}: {e}");
            None
        }
    }
}

fn fresh(
    scope: &Scope,
    s: &SessionId,
    gen: Option<u64>,
    inc: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: PROTOCOL_VERSION,
        session: s.clone(),
        request: RequestId::parse(&fresh_uuid().unwrap()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

/// A running native service on the throwaway server: its scope, session and incarnation.
fn native_running(h: &NativeHarness, prefix: &str) -> (Scope, SessionId, IncarnationId) {
    let s = SessionId::parse(&fresh_uuid().unwrap()).unwrap();
    let scope = Scope {
        deployment_id: DeploymentId::parse("exec").unwrap(),
        service_id: ServiceId::parse(&format!("{prefix}-{}", &fresh_uuid().unwrap()[..8])).unwrap(),
    };
    let c = h.capabilities().unwrap();
    let mut sp = spec();
    sp.image = Workload::default().image;
    sp.limits.disk_bytes = c.disk.map(|_| 64 << 20);
    sp.limits.wall_clock_secs = None;
    sp.profile = c.profiles.first().cloned().unwrap_or_default();
    let ok = |op: Result<Operation, BackendError>, what: &str| -> Value {
        match op {
            Ok(op) if op.is_succeeded() => succeeded(&op).clone(),
            other => panic!("{what}: {other:?}"),
        }
    };
    ok(
        h.submit(&fresh(
            &scope,
            &s,
            None,
            None,
            Mutation::Create { spec: sp },
        )),
        "create",
    );
    let prepared = ok(
        h.submit(&fresh(&scope, &s, Some(1), None, Mutation::Prepare)),
        "prepare",
    );
    let inc = IncarnationId::parse(prepared["incarnation"].as_str().unwrap()).unwrap();
    ok(
        h.submit(&fresh(&scope, &s, Some(1), Some(&inc), Mutation::Activate)),
        "activate",
    );
    (scope, s, inc)
}

/// The host path of `/workspace/<name>` in a job of the throwaway server with no admitted image.
fn workspace(h: &NativeHarness, name: &str) -> (String, PathBuf) {
    (
        format!("/workspace/{name}"),
        h.server().root().join("state").join("workspace").join(name),
    )
}

/// At grant tier, through fastenv-ns: an exec runs its command once and reports its exit, a retry
/// of the same request ID and a lost reply are answered from the journal with no second launch, and
/// a changed body under the same ID is refused.
#[test]
fn grant_tier_exec_runs_once_and_a_retry_or_a_lost_reply_never_runs_it_again() {
    let Some(h) = native("native exec") else {
        return;
    };
    let (scope, s, inc) = native_running(&h, "once");
    let (inside, host) = workspace(&h, "exec-once");
    let body = |code: i32| Mutation::Exec {
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo ran >> {inside}; exit {code}"),
        ],
        limits: Limits::default(),
    };
    let e = fresh(&scope, &s, Some(1), Some(&inc), body(6));
    let first = h.submit(&e).expect("exec");
    assert_eq!(succeeded(&first)["exit"], json!(6), "{first:?}");
    assert_eq!(h.effects(&e.request), 1, "one launch for the exec");
    assert_eq!(lines(&host), 1, "the command did not run once in the job");

    let again = h.submit(&e).expect("the retry");
    assert_eq!(again, first);
    assert_eq!(h.effects(&e.request), 1, "the retry launched again");

    let mut changed = e.clone();
    changed.body = body(7);
    match h.submit(&changed) {
        Err(BackendError::Refused(r)) => assert_eq!(r.field, "request", "{r:?}"),
        other => panic!("a changed body was not refused: {other:?}"),
    }
    assert_eq!(h.effects(&e.request), 1);

    let lost = fresh(&scope, &s, Some(1), Some(&inc), body(0));
    h.lose_next_reply();
    assert!(
        matches!(h.submit(&lost), Err(BackendError::Backend(_))),
        "the reply is lost"
    );
    assert_eq!(h.effects(&lost.request), 1);
    let retry = h.submit(&lost).expect("the retry of a lost reply");
    assert_eq!(succeeded(&retry)["exit"], json!(0), "{retry:?}");
    assert_eq!(h.effects(&lost.request), 1, "the retry launched again");
    assert_eq!(lines(&host), 2, "two exec requests, two runs");
    println!(
        "ran: grant-tier exec through {}",
        h.server().launcher().display()
    );
}

/// At grant tier: the server dies after the exec's command was launched and before its result is
/// durable. At restart the request is `unknown`, every retry answers `unknown`, and the command is
/// never launched again. A new request ID is a new exec and runs once.
#[test]
fn grant_tier_an_exec_interrupted_by_a_restart_is_unknown_and_never_run_again() {
    let Some(h) = native("native uncertain exec") else {
        return;
    };
    let (scope, s, inc) = native_running(&h, "unk");
    let (inside, host) = workspace(&h, "exec-unk");
    let body = Mutation::Exec {
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo ran >> {inside}"),
        ],
        limits: Limits::default(),
    };
    let e = fresh(&scope, &s, Some(1), Some(&inc), body.clone());
    h.die_at("result", Point::BeforeWrite, Fault::Crash);
    let died = h.submit(&e);
    assert!(
        !matches!(died, Err(BackendError::Refused(_)))
            && !matches!(&died, Ok(op) if op.is_succeeded()),
        "the server should have died after the launch: {died:?}"
    );
    assert_eq!(h.effects(&e.request), 1, "the command was launched");
    assert_eq!(lines(&host), 1, "the command ran before the death");
    let interrupted = h.restart().unwrap();
    assert!(
        interrupted.contains(&e.request),
        "recovery lists the interrupted exec: {interrupted:?}"
    );
    for round in 0..2 {
        let again = h.submit(&e).unwrap();
        assert!(again.is_unknown(), "round {round}: {again:?}");
        assert_eq!(h.effects(&e.request), 1, "round {round}: launched again");
        assert_eq!(lines(&host), 1, "round {round}: the command ran again");
        h.restart().unwrap();
    }
}

/// The catalog's exec cases run their bodies against the native server. The duplicate, the
/// changed body and the lost reply pass. The uncertain exec and the death boundaries reach their
/// bodies, never skipped for want of exec: their `unknown` and no-second-run checks run here, and
/// `grant_tier_an_exec_interrupted_by_a_restart_is_unknown_and_never_run_again` asserts them on
/// their own. Their later steps exec again on the same incarnation after a restart, and a native
/// job does not outlive the server that launched it (`fastenv-job-outlives-preparing-connection`),
/// so those steps meet an incarnation that is no longer running. They are reported not covered,
/// naming the missing adoption, with what held before them.
#[test]
fn grant_tier_the_catalog_exec_cases_run_their_bodies_against_the_native_server() {
    let Some(h) = native("native exec catalog") else {
        return;
    };
    let report = run_profile(&h, "native-worker");
    for id in [
        "retry-identity-duplicate-returns-recorded-state",
        "retry-identity-changed-body-is-refused",
        "retry-lost-reply-repeats-no-effect",
    ] {
        let r = report
            .result(id)
            .unwrap_or_else(|| panic!("{id} is not in the report"));
        println!("{id}: {:?}", r.outcome);
        assert!(
            matches!(r.outcome, Outcome::Asserted { .. }),
            "{id}: {:?}",
            r.outcome
        );
    }
    for id in [
        "retry-uncertain-exec-is-never-rerun",
        "recovery-death-at-every-durable-boundary",
    ] {
        let r = report
            .result(id)
            .unwrap_or_else(|| panic!("{id} is not in the report"));
        println!("{id}: {:?}", r.outcome);
        // The body ran: its `unknown` and no-second-run checks held, and the step that needs the
        // incarnation adopted across a restart is not covered, naming the missing adoption
        // (`fastenv-native-fault-cases-at-grant-tier`). Never a pass, never a skip.
        assert!(
            matches!(
                &r.outcome,
                Outcome::NotCovered { reason, .. }
                    if reason.contains(fastenv::conformance::native::NO_ADOPTION)
                        && reason.contains("assertions")
            ),
            "{id} reaches its body and names the missing adoption: {:?}",
            r.outcome
        );
    }
}

// ---- the defeat run ----------------------------------------------------------------

/// How often the command of one exec ran when its request ID was sent twice.
fn runs_for_one_retried_exec(tag: &str, defeat: Option<&str>) -> usize {
    let f = Fixture::new(tag);
    let extra: Vec<(&str, &str)> = defeat
        .map(|d| vec![("FASTENV_WIRE_DEFEAT", d)])
        .unwrap_or_default();
    let d = f.daemon("token", &extra);
    let c = d.client();
    // The defeated server answers every request under a fresh request ID, which
    // the client reports as a mismatched reply. The service is brought up all
    // the same, and its incarnation is read back from the snapshot.
    let s = session();
    let _ = c.submit(&envelope(
        &s,
        10,
        None,
        None,
        Mutation::Create { spec: spec() },
    ));
    let _ = c.submit(&envelope(&s, 11, Some(1), None, Mutation::Prepare));
    let snap = c.snapshot(&scope()).expect("snapshot");
    let inc = snap.services[0]
        .incarnation
        .clone()
        .expect("prepare made an incarnation");
    let _ = c.submit(&envelope(&s, 12, Some(1), Some(&inc), Mutation::Activate));
    let m = f.marker(tag);
    let e = envelope(&session(), 20, Some(1), Some(&inc), exec_marking(&m, 0));
    // The defeated server answers under a request ID the client did not send,
    // which the client reports as an error. Only the runs are counted.
    let _ = c.submit(&e);
    let _ = c.submit(&e);
    let runs = lines(&m);
    stop(&c, 30, &inc);
    drop(c);
    d.kill();
    runs
}

/// Defeat run. With durable request verification off, the same request ID sent
/// twice runs the command twice. With it on, the retry is answered from the
/// record and the command runs once.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_durable_request_verification_a_retried_exec_runs_twice() {
    assert_eq!(
        runs_for_one_retried_exec("ddr-on", None),
        1,
        "with durable request verification on, one request ID runs once"
    );
    assert_eq!(
        runs_for_one_retried_exec("ddr-off", Some("no-durable-request")),
        2,
        "the defeat run: with it off the retry runs the command again, so the \
         check is load-bearing"
    );
}
