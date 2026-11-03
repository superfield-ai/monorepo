// wire_agent_job.rs — the native agent host frames answered for a REAL job, over a real unix socket against the
// real in-process server (feature `ctl-native-agent-turn-run`, fastenv side).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The native agent host frames, as implemented" and "The native agent
//     turn, as observed"
//   - ctl/docs/architecture.md, "The native agent sandbox"
//
// What is real here: the server, the token gate, the journal, the relay table, the redacting log pipeline, the
// socket, and a forked `/bin/sh` that the server prepares, activates, stops and removes. The job prints a reply
// line and the three frames are driven while it lives and after it ends.
//
// What is a fixture: the cgroup tree (files, `wire_server::fixture`) and the launcher (a forked child that holds
// at the same barrier code fastenv-ns runs and whose stdout is the capture pipe). No isolation, no mount and no
// network namespace is claimed. The cgroup holds the one pid the fixture placed, so a grandchild the job forks is
// NOT in its inventory here. That is the real cgroup's job and is not observed at this tier.
//
// Defeat runs:
//   - `defeat_run_skipping_child_cleanup_on_cancel_leaks_the_process`: a cancel that never removes the job leaves
//     the process alive and the inventory non-empty, and the leak check this file uses catches it.
//   - `defeat_run_without_the_agent_switch_the_job_frames_are_refused`: a server with `Config::agent` off refuses
//     the frames for the same live job.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::launcher::barrier::host_boot_id;
use fastenv::launcher::barrier::{read_line, Held, HoldLauncher};
use fastenv::log_pipeline::detect::{Fingerprints, Redactor};
use fastenv::log_pipeline::{Monitoring, Settings};
use fastenv::ns;
use fastenv::relay::{Class, Declarations, Declared, Target};
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture, LogCapture};
use serde_json::{json, Value};

const PRINCIPAL: &str = "agent-user";
const DEPLOYMENT: &str = "monorepo";
const JOB: &str = "agent-job";
const REPLY: &str = "vendor-reply-line";
const HOSTS: [&str; 2] = ["api.anthropic.com", "github.com"];

fn digest() -> String {
    format!("sha256:{}", "e".repeat(64))
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

/// A fixture launcher with no isolation. See the file header.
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
        // SAFETY: the child makes only async-signal-safe calls on memory prepared above, then execs or exits.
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
                    || libc::dup2(ho, 1) < 0
                    || libc::dup2(ho, 2) < 0
                    || libc::dup2(hs, ns::STATUS_FD) < 0
                    || libc::dup2(hb, ns::BARRIER_FD) < 0
                {
                    libc::_exit(ns::SETUP_FAILED);
                }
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
            relay_agent: None,
        })
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    sock: PathBuf,
    token: String,
    next: std::cell::Cell<u64>,
}

fn rig(agent: bool) -> Rig {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix("fe-agentjob-")
        .tempdir_in(base)
        .unwrap();
    let host = fixture::Host::new(&tmp.path().join("host")).unwrap();
    let job = tmp.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        tmp.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.agent = agent;
    cfg.profiles = vec!["native-agent".into()];
    cfg.relay = Some(Arc::new(
        Declarations::load(vec![Declared {
            name: "vendor".into(),
            class: Class::VendorConnect,
            protocol: "tcp".into(),
            listen_port: Some(3128),
            to: Target::Connect {
                hosts: HOSTS.iter().map(|h| h.to_string()).collect(),
                max_tunnel_bytes: 1 << 20,
                idle_timeout_ms: 10_000,
            },
            slots: 4,
            max_buffer_bytes: 64 << 10,
            health_paths: vec![],
        }])
        .expect("the relay table"),
    ));
    let mut settings = Settings::new("grant-root");
    settings.max_segment_bytes = 4096;
    cfg.capture = Some(LogCapture {
        settings,
        monitoring: Monitoring::Declared,
        redactor: Redactor::new(Fingerprints::new([7u8; 32])),
    });
    let server = wire_server::Server::open(
        cfg,
        Arc::new(CapturingHold { dir: job }),
        Box::new(host.probe()),
    )
    .unwrap();
    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(Enrollment::controller(
            PRINCIPAL,
            &peer,
            &host_boot_id().unwrap(),
        ))
        .unwrap();
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    let grant = Grant {
        ops: set(&[
            "capabilities",
            "create",
            "prepare",
            "activate",
            "status",
            "operation",
            "stop",
            "remove",
            "agent_endpoint",
            "agent_output",
            "agent_inventory",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[JOB]),
        images: set(&[&digest()]),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: set(&["grant"]),
        profiles: set(&["native-agent"]),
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
    };
    let issued = server
        .authority()
        .issue_root(PRINCIPAL, "job-wire-agent-job", grant, None, None)
        .expect("issue the caller's token");
    let sock = tmp.path().join("s");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    Rig {
        token: issued.token.expose().to_owned(),
        _tmp: tmp,
        sock,
        next: std::cell::Cell::new(100),
    }
}

fn scope() -> Value {
    json!({"deployment_id": DEPLOYMENT, "service_id": JOB})
}

impl Rig {
    fn call(&self, mut line: Value) -> Value {
        let s = UnixStream::connect(&self.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut w = s.try_clone().unwrap();
        line["token"] = Value::String(self.token.clone());
        writeln!(w, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
    }

    /// One lifecycle mutation against the job. Returns the operation's result.
    fn mutate(
        &self,
        generation: Option<u64>,
        incarnation: Option<&str>,
        body: Value,
    ) -> Result<Value, String> {
        let n = self.next.get();
        self.next.set(n + 1);
        let v = self.call(json!({
            "protocol": 1, "session": uuid(1), "request": uuid(n),
            "scope": scope(), "expected_generation": generation,
            "incarnation": incarnation, "body": body,
        }));
        if v["ok"] != json!(true) {
            return Err(v.to_string());
        }
        let op = &v["result"];
        match op["state"].as_str() {
            Some("succeeded") => Ok(op["result"].clone()),
            other => Err(format!("state {other:?}: {op}")),
        }
    }

    fn spec(&self, command: &str) -> Value {
        json!({
            "image": {"repository": "acme/agent", "digest": digest()},
            "command": ["/bin/sh", "-c", command],
            "env": {}, "network": {"egress": [], "ingress": []},
            "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                       "disk_bytes": 64u64 << 20, "wall_clock_secs": 0},
            "tier": "grant", "profile": "native-agent",
            "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
        })
    }

    /// create, prepare, activate. Returns the incarnation and the held pid.
    fn start(&self, command: &str) -> (String, u32) {
        self.mutate(
            None,
            None,
            json!({"op": "create", "spec": self.spec(command)}),
        )
        .expect("create");
        let prepared = self
            .mutate(Some(1), None, json!({"op": "prepare"}))
            .expect("prepare");
        let inc = prepared["incarnation"].as_str().unwrap().to_owned();
        let activated = self
            .mutate(Some(1), Some(&inc), json!({"op": "activate"}))
            .expect("activate");
        (inc, activated["pid"].as_u64().unwrap() as u32)
    }

    fn frame(&self, q: &str) -> Value {
        self.call(json!({"protocol": 1, "query": q, "scope": scope()}))
    }

    fn lifecycle(&self) -> String {
        let v = self.call(json!({"protocol": 1, "query": "snapshot", "scope": scope()}));
        let services = v["result"]["services"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        services
            .iter()
            .find(|s| s["scope"] == scope())
            .and_then(|s| s["lifecycle"].as_str())
            .unwrap_or("absent")
            .to_owned()
    }

    fn wait_for(&self, what: &str, f: impl Fn(&Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !f(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    let exists = unsafe { libc::kill(pid as i32, 0) == 0 };
    exists
        && std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| !s.contains(") Z "))
            .unwrap_or(false)
}

fn refusal_name(v: &Value) -> String {
    assert_eq!(v["ok"], json!(false), "expected a refusal: {v}");
    v["error"]["refusal"]["field"]
        .as_str()
        .unwrap_or_else(|| panic!("a named refusal: {v}"))
        .to_owned()
}

/// The leak check a cancelled turn must pass: the pid is gone and the inventory lists nothing. `Err` says what
/// leaked.
fn leak_check(r: &Rig, pid: u32) -> Result<(), String> {
    if alive(pid) {
        return Err(format!("process {pid} is still alive"));
    }
    let inv = r.frame("agent_inventory");
    if inv["ok"] != json!(true) {
        return Err(format!("the inventory was not observed: {inv}"));
    }
    let left = inv["result"]["descendants"].as_array().unwrap();
    if !left.is_empty() {
        return Err(format!("the inventory still lists {left:?}"));
    }
    Ok(())
}

/// Cancel mid-turn the way ctl does: stop the exact incarnation, then remove it. `cleanup` false is the defeat.
fn cancel(r: &Rig, inc: &str, cleanup: bool) {
    if !cleanup {
        return;
    }
    r.mutate(Some(1), Some(inc), json!({"op": "stop", "grace_secs": 1}))
        .expect("stop");
    r.wait_for("the job to end", |r| {
        matches!(r.lifecycle().as_str(), "exited" | "failed")
    });
    r.mutate(Some(1), Some(inc), json!({"op": "remove"}))
        .expect("remove");
}

#[test]
fn the_three_frames_answer_for_a_job_that_runs_prints_and_ends() {
    let r = rig(true);
    let e = r.call(json!({"protocol": 1, "query": "agent_endpoint", "name": "vendor"}));
    assert_eq!(e["ok"], true, "{e}");
    assert_eq!(e["result"]["class"], "vendor_connect");
    assert_eq!(e["result"]["hosts"], json!(HOSTS));

    // The job prints a reply line and exits 0 after a short pause, so there is a window in which it lives.
    let (inc, pid) = r.start(&format!("echo {REPLY}; sleep 2"));

    // While it lives: its pid is in the inventory, and its output is not a reply yet, refused by name.
    let inv = r.frame("agent_inventory");
    assert_eq!(inv["ok"], true, "{inv}");
    assert_eq!(inv["result"]["incarnation"], json!(inc));
    assert_eq!(inv["result"]["complete"], true);
    assert!(
        inv["result"]["descendants"]
            .as_array()
            .unwrap()
            .contains(&json!(pid)),
        "the running job's pid is listed: {inv}"
    );
    let live_out = r.frame("agent_output");
    assert_eq!(
        refusal_name(&live_out),
        "output-incomplete",
        "a running job's output is not a reply: {live_out}"
    );

    // After its output stream ends: the output is the redacted public stream, bound by length and digest. The
    // server records no natural exit (the lifecycle stays `running` until a `stop`), which is a finding, not a
    // property this test relies on.
    r.wait_for("the output stream to end", |r| {
        r.frame("agent_output")["ok"] == json!(true)
    });
    let out = r.frame("agent_output");
    let hex = out["result"]["output_hex"].as_str().unwrap();
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    assert!(
        String::from_utf8_lossy(&bytes).contains(REPLY),
        "the job's printed line reached the frame: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(out["result"]["bytes"], json!(bytes.len()));
    assert!(out["result"]["sha256"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    assert_eq!(
        r.lifecycle(),
        "running",
        "the server did not record the job's natural exit"
    );
    // A stop records the exit. After removal the incarnation is `removed`, the cgroup is gone, and the inventory
    // is empty.
    cancel(&r, &inc, true);
    assert_eq!(leak_check(&r, pid), Ok(()));
}

#[test]
fn cancel_mid_turn_leaves_no_process() {
    let r = rig(true);
    let (inc, pid) = r.start(&format!("echo {REPLY}; exec sleep 600"));
    assert!(alive(pid), "the job runs before the cancel");
    cancel(&r, &inc, true);
    assert_eq!(
        leak_check(&r, pid),
        Ok(()),
        "cancel and remove leak nothing"
    );
}

/// Defeat run: skip the child cleanup on cancel. The process lives on, the inventory lists it, and the leak check
/// this file relies on reports it, so the test above is load-bearing.
#[test]
fn defeat_run_skipping_child_cleanup_on_cancel_leaks_the_process() {
    let r = rig(true);
    let (inc, pid) = r.start(&format!("echo {REPLY}; exec sleep 600"));
    cancel(&r, &inc, false);
    let leak = leak_check(&r, pid);
    assert!(leak.is_err(), "the defeated cancel must leak: {leak:?}");
    // Clean up the leak this defeat made so the test host keeps no stray process.
    // SAFETY: the pid is the child this test's server forked.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    r.wait_for("the leaked job to die", |_| !alive(pid));
}

#[test]
fn a_scope_the_grant_does_not_name_is_refused_for_the_job_frames() {
    let r = rig(true);
    let (_inc, pid) = r.start("exec sleep 600");
    for q in ["agent_output", "agent_inventory"] {
        let v = r.call(json!({
            "protocol": 1, "query": q,
            "scope": {"deployment_id": DEPLOYMENT, "service_id": "another-worktrees-job"},
        }));
        assert_eq!(v["ok"], false, "{q}: {v}");
        assert_eq!(v["error"]["kind"], "refused", "{q}: {v}");
    }
    // The same frames with a scope that is granted but has no job of this principal are no such scope.
    // SAFETY: the pid is the child this test's server forked.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

#[test]
fn defeat_run_without_the_agent_switch_the_job_frames_are_refused() {
    let off = rig(false);
    let on = rig(true);
    let (_i1, p1) = off.start("exec sleep 600");
    let (_i2, p2) = on.start("exec sleep 600");
    for q in ["agent_output", "agent_inventory"] {
        let v = off.frame(q);
        assert_eq!(v["ok"], false, "{q}: {v}");
        assert_eq!(v["error"]["kind"], "refused", "{q}: {v}");
    }
    assert_eq!(on.frame("agent_inventory")["ok"], true);
    for p in [p1, p2] {
        // SAFETY: each pid is a child a test server forked.
        unsafe { libc::kill(p as i32, libc::SIGKILL) };
    }
}

/// ctl's job spec, the file `ctl/crates/sandbox/tests/fixtures/native_ci_job_spec.json` that ctl's own test pins to
/// what `native_wire.rs` sends. Two fields are changed. The profile, because this rig serves `native-agent`. And
/// `limits.wall_clock_secs`, set to 0, because a timed job is refused at prepare as `watchdog-unavailable` unless a
/// live domain watchdog holds the domain, and this rig runs none (a finding, recorded in the seam document). The
/// memory, cpus, pids and disk bounds, the tier, image, network and credentials are ctl's, verbatim.
fn ctl_spec() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ctl/crates/sandbox/tests/fixtures/native_ci_job_spec.json");
    let mut spec: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("ctl's spec"))
            .expect("ctl's spec is JSON");
    spec["profile"] = json!("native-agent");
    spec["limits"]["wall_clock_secs"] = json!(0);
    spec
}

/// `ctl-native-wire-limits-and-unattested-runner`: the real server accepts ctl's bounded job spec at prepare.
#[test]
fn ctl_job_spec_with_bounded_limits_is_accepted_at_prepare() {
    let r = rig(true);
    r.mutate(None, None, json!({"op": "create", "spec": ctl_spec()}))
        .expect("create");
    let prepared = r
        .mutate(Some(1), None, json!({"op": "prepare"}))
        .expect("the real server accepts ctl's limits at prepare");
    let inc = prepared["incarnation"].as_str().unwrap().to_owned();
    let activated = r
        .mutate(Some(1), Some(&inc), json!({"op": "activate"}))
        .expect("activate");
    let pid = activated["pid"].as_u64().unwrap() as u32;
    cancel(&r, &inc, true);
    assert_eq!(leak_check(&r, pid), Ok(()));
}

/// Defeat run: the spec ctl used to send, `limits.cpus: null`, is refused at prepare, naming `limits.cpus`.
#[test]
fn defeat_run_ctl_spec_with_null_cpus_is_refused_at_prepare_by_name() {
    let r = rig(true);
    let mut spec = ctl_spec();
    spec["limits"]["cpus"] = Value::Null;
    r.mutate(None, None, json!({"op": "create", "spec": spec}))
        .expect("create");
    let err = r
        .mutate(Some(1), None, json!({"op": "prepare"}))
        .expect_err("prepare must refuse an unbounded cpus");
    assert!(err.contains("limits.cpus"), "{err}");
    assert!(err.contains("unbounded-limit"), "{err}");
}
