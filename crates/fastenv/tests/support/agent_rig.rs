// agent_rig.rs — the in-process real-server rig for the native agent host frames, shared by `wire_agent_job.rs` and
// `wire_vendor_cli.rs` (feature `native-agent-vendor-cli-conformance`). Moved out of `wire_agent_job.rs` unchanged
// except for `pub`. See that file's header for what is real here (the server, the token gate, the journal, the relay
// table, the log pipeline, the socket) and what is a fixture (the cgroup tree and the launcher: no isolation, no
// mount and no network namespace is claimed).
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

pub const PRINCIPAL: &str = "agent-user";
pub const DEPLOYMENT: &str = "monorepo";
pub const JOB: &str = "agent-job";
pub const REPLY: &str = "vendor-reply-line";
pub const HOSTS: [&str; 2] = ["api.anthropic.com", "github.com"];

pub fn digest() -> String {
    format!("sha256:{}", "e".repeat(64))
}

pub fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

/// A fixture launcher with no isolation. See the file header.
pub struct CapturingHold {
    pub dir: PathBuf,
    /// Every bind the server handed `prepare_mounted`, as (source, target, read_only).
    pub binds: Arc<Mutex<Vec<(PathBuf, PathBuf, bool)>>>,
}

impl HoldLauncher for CapturingHold {
    fn name(&self) -> String {
        "capturing-hold".into()
    }

    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        let p = self.dir.join(format!("sentinel-{tag}"));
        (p.display().to_string(), p)
    }

    fn mounts_job_root_and_volumes(&self) -> bool {
        true
    }

    fn prepare_mounted(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &fastenv::relay::AgentSpec,
        mounts: &fastenv::launcher::barrier::JobMounts,
    ) -> std::io::Result<Held> {
        if mounts.root.is_some() {
            return Err(std::io::Error::other("the fixture mounts no image root"));
        }
        let mut rewritten = argv.to_vec();
        let mut binds: Vec<_> = mounts.binds.iter().collect();
        // The longest target first, so `/workspace/x` is not rewritten by `/workspace`.
        binds.sort_by_key(|b| std::cmp::Reverse(b.target.as_os_str().len()));
        for b in binds {
            self.binds
                .lock()
                .unwrap()
                .push((b.source.clone(), b.target.clone(), b.read_only));
            for a in rewritten.iter_mut() {
                *a = a.replace(
                    &b.target.display().to_string(),
                    &b.source.display().to_string(),
                );
            }
        }
        self.prepare_relayed(&rewritten, barrier, job_ends, agent)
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
            // SCOUT(fastenv-every-release-confirms-cleanup) TEST: delete this initialiser if
            // Held.relay_agent is removed. It is the rig most wire_agent_job tests use.
            relay_agent: None,
        })
    }
}

pub struct Rig {
    pub _tmp: tempfile::TempDir,
    pub state: PathBuf,
    pub binds: Arc<Mutex<Vec<(PathBuf, PathBuf, bool)>>>,
    pub sock: PathBuf,
    pub token: String,
    pub next: std::cell::Cell<u64>,
}

pub fn rig(agent: bool) -> Rig {
    rig_with(agent, &[], false)
}

/// `mounts` are the agent volume names the grant names. `no_natural_exit` is the defeat of the exit supervisor.
pub fn rig_with(agent: bool, mounts: &[&str], no_natural_exit: bool) -> Rig {
    rig_full(agent, true, mounts, no_natural_exit)
}

pub fn rig_full(agent: bool, agent_volumes: bool, mounts: &[&str], no_natural_exit: bool) -> Rig {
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
    cfg.agent_volumes = agent_volumes;
    if no_natural_exit {
        cfg.defeat = wire_server::Defeat::NoNaturalExit;
    }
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
    let state = tmp.path().join("state");
    let binds = Arc::new(Mutex::new(Vec::new()));
    let server = wire_server::Server::open(
        cfg,
        Arc::new(CapturingHold {
            dir: job,
            binds: Arc::clone(&binds),
        }),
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
            "agent_volume_create",
            "agent_volume_put",
            "agent_volume_remove",
            "agent_volume_list",
            "agent_volume_read",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[JOB]),
        images: set(&[&digest()]),
        endpoints: BTreeSet::new(),
        mounts: set(mounts),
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
        // SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: drop this `delegate` field when Grant.delegate is deleted.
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
        state,
        binds,
        sock,
        next: std::cell::Cell::new(100),
    }
}

pub fn scope() -> Value {
    json!({"deployment_id": DEPLOYMENT, "service_id": JOB})
}

impl Rig {
    pub fn call(&self, mut line: Value) -> Value {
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
    pub fn mutate(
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

    pub fn spec_with(&self, command: &str, volumes: Value) -> Value {
        json!({
            "image": {"repository": "acme/agent", "digest": digest()},
            "command": ["/bin/sh", "-c", command],
            "env": {}, "network": {"egress": [], "ingress": []},
            "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                       "disk_bytes": 64u64 << 20, "wall_clock_secs": 0},
            "tier": "grant", "profile": "native-agent",
            "credentials": {"mode": "none"}, "volumes": volumes, "files": [], "readiness": null,
        })
    }

    /// create, prepare, activate. Returns the incarnation and the held pid.
    pub fn start(&self, command: &str) -> (String, u32) {
        self.start_with(command, json!([])).expect("start")
    }

    /// As `start`, with `volumes` in the spec. An `Err` is the refusal text of the first step that refused.
    pub fn start_with(&self, command: &str, volumes: Value) -> Result<(String, u32), String> {
        self.mutate(
            None,
            None,
            json!({"op": "create", "spec": self.spec_with(command, volumes)}),
        )?;
        let prepared = self.mutate(Some(1), None, json!({"op": "prepare"}))?;
        let inc = prepared["incarnation"].as_str().unwrap().to_owned();
        let activated = self
            .mutate(Some(1), Some(&inc), json!({"op": "activate"}))
            .expect("activate");
        Ok((inc, activated["pid"].as_u64().unwrap() as u32))
    }

    /// The snapshot row of the job's scope.
    pub fn row(&self) -> Value {
        let v = self.call(json!({"protocol": 1, "query": "snapshot", "scope": scope()}));
        v["result"]["services"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s["scope"] == scope())
            .unwrap_or(Value::Null)
    }

    pub fn volume_create(&self, name: &str) {
        let v = self.frame_with(
            json!({"query": "agent_volume_create", "name": name, "quota_bytes": 1 << 20}),
        );
        assert_eq!(v["ok"], true, "{v}");
    }

    pub fn frame_with(&self, mut v: Value) -> Value {
        v["protocol"] = json!(1);
        self.call(v)
    }

    pub fn frame(&self, q: &str) -> Value {
        self.call(json!({"protocol": 1, "query": q, "scope": scope()}))
    }

    pub fn lifecycle(&self) -> String {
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

    pub fn wait_for(&self, what: &str, f: impl Fn(&Rig) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !f(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

pub fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    let exists = unsafe { libc::kill(pid as i32, 0) == 0 };
    exists
        && std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| !s.contains(") Z "))
            .unwrap_or(false)
}

pub fn refusal_name(v: &Value) -> String {
    assert_eq!(v["ok"], json!(false), "expected a refusal: {v}");
    v["error"]["refusal"]["field"]
        .as_str()
        .unwrap_or_else(|| panic!("a named refusal: {v}"))
        .to_owned()
}

/// The leak check a cancelled turn must pass: the pid is gone and the inventory lists nothing. `Err` says what
/// leaked.
pub fn leak_check(r: &Rig, pid: u32) -> Result<(), String> {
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
pub fn cancel(r: &Rig, inc: &str, cleanup: bool) {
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

/// True once the job's scope reads `exited` with a recorded exit, within `within`.
pub fn exit_recorded(r: &Rig, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        let row = r.row();
        if row["lifecycle"] == "exited" && !row["exit"].is_null() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn tree_of(r: &Rig, name: &str) -> PathBuf {
    fastenv::agent_volume_wire::tree_dir(
        &fastenv::agent_volume_wire::store_root(&r.state),
        PRINCIPAL,
        name,
    )
    .unwrap_or_else(|| panic!("{name} has no tree"))
}

pub fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Rig {
    pub fn put_file(&self, vol: &str, path: &str, bytes: &[u8]) -> Value {
        self.frame_with(
            json!({"query": "agent_volume_put", "name": vol, "path": path,
            "kind": "file", "offset": 0, "data_hex": hex_of(bytes)}),
        )
    }

    pub fn put_dir(&self, vol: &str, path: &str) -> Value {
        self.frame_with(
            json!({"query": "agent_volume_put", "name": vol, "path": path, "kind": "dir"}),
        )
    }

    /// As `start_with`, with an exact argv in place of `sh -c`.
    pub fn start_argv(&self, argv: Vec<String>, volumes: Value) -> Result<(String, u32), String> {
        let mut spec = self.spec_with("true", volumes);
        spec["command"] = json!(argv);
        self.mutate(None, None, json!({"op": "create", "spec": spec}))?;
        let prepared = self.mutate(Some(1), None, json!({"op": "prepare"}))?;
        let inc = prepared["incarnation"].as_str().unwrap().to_owned();
        let activated = self
            .mutate(Some(1), Some(&inc), json!({"op": "activate"}))
            .expect("activate");
        Ok((inc, activated["pid"].as_u64().unwrap() as u32))
    }

    pub fn read_frame(&self, body: Value) -> Value {
        let mut v = json!({"query": "agent_volume_read"});
        for (k, x) in body.as_object().unwrap() {
            v[k] = x.clone();
        }
        self.frame_with(v)
    }
}
