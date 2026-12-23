//! The supervisor with `ccsd-proxy` targets (feature
//! `ccsd-m2-installer-starts-proxy-per-session`).
//!
//! REAL: the supervisor's threads, fork and exec, the pre-exec step, the
//! kernel's process lifecycle and the argument builder. FIXTURE: the proxy is
//! `/bin/sh` running a script that writes its argv to a file and sleeps. The
//! UIDs are this host's one UID, so the cross-UID cases are `launch_path_for`
//! with a fake daemon UID, never a second real account. The real `ccsd-proxy`
//! under the real `ccsd` daemon is in `tests/daemon_proxy_supervision.rs`.
//!
//! - `the_proxy_argv_is_exactly_the_flags_ccsd_proxy_takes_and_holds_no_credential`
//! - `a_proxy_starts_per_bound_session_with_an_empty_environment_and_restarts_on_exit`
//! - `a_new_bind_replaces_the_proxy_of_the_old_session_and_stop_ends_it`
//! - `a_proxy_that_keeps_exiting_is_restarted_with_a_doubling_backoff`
//! - `a_proxy_workload_the_daemon_cannot_launch_is_refused_by_uid`
//! - `the_workload_file_has_no_credential_field_and_names_a_port`
//! - `defeat_run_a_secret_in_an_argument_is_caught_by_the_process_check`

use super::*;

fn me() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(300);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn proxy_workload(name: &str, uid: u32) -> ProxyWorkload {
    ProxyWorkload {
        workload: name.into(),
        workload_uid: uid,
        broker_uid: me(),
        broker_gid: None,
        listen: "127.0.0.1:18443".parse().unwrap(),
        ca_out: PathBuf::from("/opt/ccsd-x/child-ca.pem"),
        upstream_ca: PathBuf::from("/opt/ccsd-y/upstream-ca.pem"),
        path: "/app/key".into(),
        adapter: "github".into(),
        auth_header: "authorization".into(),
        auth_prefix: Some("Bearer ".into()),
        methods: vec!["GET".into(), "POST".into()],
        allowed_destinations: BTreeSet::from(["api.example.test:443".to_string()]),
        scopes: BTreeSet::from(["chat".to_string()]),
        max_body: Some(4096),
        read_deadline_ms: Some(2000),
        monitor_socket: Some(PathBuf::from("/opt/ccsd-x/monitor.sock")),
        fastenv_service: None,
        #[cfg(feature = "test-plaintext-upstream")]
        test_pin_upstream: None,
    }
}

fn pg_workload(name: &str, uid: u32) -> WorkloadBroker {
    WorkloadBroker {
        workload: name.into(),
        workload_uid: uid,
        broker_uid: me(),
        broker_gid: None,
        socket_dir: PathBuf::from("/nonexistent-endpoint-dir"),
        socket_number: 6546,
        upstream: "127.0.0.1:6547".into(),
        path: "/app/db".into(),
        database: "appdb".into(),
        role: "app".into(),
        scopes: BTreeSet::new(),
        upstream_tls_ca: None,
        upstream_tls_name: None,
        channel_binding: None,
        fastenv_service: None,
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    sup: Supervisor,
    lines: Arc<Mutex<Vec<String>>>,
}

fn fixture(tag: &str, script_tail: &str, targets: Vec<Target>) -> Fixture {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(&format!("ccsd-psup-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let script = format!(
        "cat /proc/$$/environ > '{0}/env.'$$; printf '%s\\n' \"$@\" > '{0}/args.'$$; {script_tail}",
        dir.path().display()
    );
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let sup = Supervisor::start_targets_for_test(
        PathBuf::from("/core.sock"),
        ChildCommand {
            program: "/bin/sh".into(),
            leading: vec!["-c".into(), script.into(), "fake-proxy".into()],
        },
        targets,
        Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_owned())),
        Defeat::default(),
    )
    .unwrap();
    Fixture { dir, sup, lines }
}

impl Fixture {
    fn argv(&self, pid: u32) -> Vec<String> {
        let p = self.dir.path().join(format!("args.{pid}"));
        wait_for("the proxy's argv file", || {
            std::fs::read_to_string(&p).is_ok_and(|s| s.contains("--allow-destination"))
        });
        std::fs::read_to_string(&p)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn running(&self, name: &str) -> u32 {
        let mut pid = None;
        wait_for("a running proxy", || {
            pid = self.sup.status(name).unwrap().pid;
            pid.is_some()
        });
        pid.unwrap()
    }
}

#[test]
fn the_proxy_argv_is_exactly_the_flags_ccsd_proxy_takes_and_holds_no_credential() {
    let w = proxy_workload("app", 4242);
    let a: Vec<String> = w
        .proxy_args(Path::new("/core.sock"), &[1; 16], &[2; 16])
        .into_iter()
        .map(|s| s.into_string().unwrap())
        .collect();
    let flag = |k: &str| {
        let i = a
            .iter()
            .position(|x| x == k)
            .unwrap_or_else(|| panic!("no {k}: {a:?}"));
        a[i + 1].clone()
    };
    assert_eq!(flag("--core-socket"), "/core.sock");
    assert_eq!(flag("--broker-uid"), me().to_string());
    assert_eq!(flag("--session-id"), hex::encode([1u8; 16]));
    assert_eq!(flag("--incarnation-id"), hex::encode([2u8; 16]));
    assert_eq!(flag("--listen"), "127.0.0.1:18443");
    assert_eq!(flag("--ca-out"), "/opt/ccsd-x/child-ca.pem");
    assert_eq!(flag("--upstream-ca"), "/opt/ccsd-y/upstream-ca.pem");
    assert_eq!(flag("--path"), "/app/key");
    assert_eq!(flag("--adapter"), "github");
    assert_eq!(flag("--auth-header"), "authorization");
    assert_eq!(flag("--auth-prefix"), "Bearer ");
    assert_eq!(flag("--allow-destination"), "api.example.test:443");
    assert_eq!(flag("--scope"), "chat");
    assert_eq!(flag("--max-body"), "4096");
    assert_eq!(flag("--read-deadline-ms"), "2000");
    assert_eq!(flag("--monitor-socket"), "/opt/ccsd-x/monitor.sock");
    assert_eq!(a.iter().filter(|x| *x == "--method").count(), 2);
    // Every flag is one `programs/ccsd_proxy.rs` parses. A flag it does not take
    // would make the real proxy exit 2 and the supervisor restart it forever.
    let known = [
        "--core-socket",
        "--broker-uid",
        "--session-id",
        "--incarnation-id",
        "--listen",
        "--ca-out",
        "--upstream-ca",
        "--path",
        "--adapter",
        "--auth-header",
        "--auth-prefix",
        "--method",
        "--allow-destination",
        "--scope",
        "--max-body",
        "--read-deadline-ms",
        "--monitor-socket",
    ];
    for x in a.iter().filter(|x| x.starts_with("--")) {
        assert!(known.contains(&x.as_str()), "unknown flag {x}");
    }
    // Neither the workload type nor the arguments hold a credential: there is
    // no field to carry one. The release is core's reply over its socket.
    assert!(a.iter().all(|x| !x.to_lowercase().contains("secret")));
    assert!(a.iter().all(|x| x != "--token"));
}

#[test]
fn a_proxy_starts_per_bound_session_with_an_empty_environment_and_restarts_on_exit() {
    let f = fixture(
        "start",
        "exec sleep 600",
        vec![
            Target::Proxy(proxy_workload("web", 4242)),
            Target::Pg(pg_workload("db", 4242)),
        ],
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.sup.status("web").unwrap(), Status::default());
    // Another principal's bind, and an unconfigured service, start nothing.
    assert!(!f
        .sup
        .bound(4343, workload_service_id("web"), [1; 16], [2; 16]));
    assert!(!f
        .sup
        .bound(4242, workload_service_id("nobody"), [1; 16], [2; 16]));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.sup.status("web").unwrap().starts, 0);

    assert!(f
        .sup
        .bound(4242, workload_service_id("web"), [1; 16], [2; 16]));
    let pid = f.running("web");
    let args = f.argv(pid);
    assert!(args.contains(&hex::encode([1u8; 16])), "{args:?}");
    assert!(args.contains(&"--listen".to_string()));
    assert_eq!(
        f.sup.status("db").unwrap().starts,
        0,
        "the pg workload is another service"
    );
    // The supervised process started with no environment at all, so no
    // credential. The stand-in copied its own initial environment.
    let environ = std::fs::read(f.dir.path().join(format!("env.{pid}"))).unwrap();
    assert!(
        environ.is_empty(),
        "the proxy got an environment: {environ:?}"
    );

    // SAFETY: SIGKILL to the proxy this supervisor started.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for("a restart", || {
        let s = f.sup.status("web").unwrap();
        s.starts == 2 && s.pid.is_some_and(|p| p != pid)
    });
    assert_eq!(f.sup.status("web").unwrap().session, Some([1; 16]));
    let log = f.lines.lock().unwrap().join("\n");
    assert!(log.contains("started ccsd-proxy for workload web"), "{log}");
    assert!(log.contains("restarting"), "{log}");
}

#[test]
fn a_new_bind_replaces_the_proxy_of_the_old_session_and_stop_ends_it() {
    let f = fixture(
        "replace",
        "exec sleep 600",
        vec![Target::Proxy(proxy_workload("web", 4242))],
    );
    let svc = workload_service_id("web");
    f.sup.bound(4242, svc, [1; 16], [2; 16]);
    let first = f.running("web");
    f.sup.bound(4242, svc, [3; 16], [4; 16]);
    wait_for("the replacement", || {
        let s = f.sup.status("web").unwrap();
        s.session == Some([3; 16]) && s.pid.is_some_and(|p| p != first)
    });
    wait_for("the old session's proxy to end", || !alive(first));
    let second = f.sup.status("web").unwrap().pid.unwrap();
    assert!(f.argv(second).contains(&hex::encode([3u8; 16])));
    f.sup.stop();
    assert!(!alive(second), "a proxy outlived the supervisor");
    f.sup.bound(4242, svc, [5; 16], [6; 16]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        f.sup.status("web").unwrap().pid,
        None,
        "a bind after stop started a proxy"
    );
}

#[test]
fn a_proxy_that_keeps_exiting_is_restarted_with_a_doubling_backoff() {
    let f = fixture(
        "backoff",
        "exit 3",
        vec![Target::Proxy(proxy_workload("web", 4242))],
    );
    f.sup
        .bound(4242, workload_service_id("web"), [1; 16], [2; 16]);
    wait_for("three restarts", || {
        f.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains("ccsd-proxy pid") && l.contains("restarting in"))
            .count()
            >= 3
    });
    let waits: Vec<String> = f
        .lines
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("restarting in"))
        .take(3)
        .map(|l| l.rsplit("restarting in ").next().unwrap().to_string())
        .collect();
    assert_eq!(
        waits,
        ["250 ms", "500 ms", "1000 ms"],
        "the backoff does not double"
    );
    f.sup.stop();
}

#[test]
fn a_proxy_workload_the_daemon_cannot_launch_is_refused_by_uid() {
    // Never root, whatever the daemon holds.
    let mut w = proxy_workload("web", 4242);
    w.broker_uid = 0;
    let r = Supervisor::start_targets(
        PathBuf::from("/core.sock"),
        Programs::default(),
        vec![Target::Proxy(w)],
        Arc::new(|_: &str| {}),
    );
    let (name, why) = r.err().expect("a root broker UID starts");
    assert_eq!((name.as_str(), why), ("web", LaunchRefusal::RootBroker));

    // Another UID without the capabilities is refused, naming the UID. The
    // daemon UID is a fake one: this host has one real account.
    let why = launch_path_for(4242, Some(4242), 1000, false).unwrap_err();
    assert!(why.to_string().contains("UID 4242"), "{why}");
    assert!(why.to_string().contains("CAP_SETUID"), "{why}");
    // On this host the real check agrees with the fake one.
    let other = if me() == 4242 { 4243 } else { 4242 };
    let mut w = proxy_workload("web", 4242);
    w.broker_uid = other;
    w.broker_gid = Some(other);
    let can = has_capability(CAP_SETUID) && has_capability(CAP_SETGID);
    let r = Supervisor::start_targets(
        PathBuf::from("/core.sock"),
        Programs::default(),
        vec![Target::Proxy(w)],
        Arc::new(|_: &str| {}),
    );
    assert_eq!(r.is_ok(), can);
    if let Err((name, why)) = r {
        assert_eq!(name, "web");
        assert!(why.to_string().contains(&other.to_string()), "{why}");
    }
}

#[test]
fn the_workload_file_has_no_credential_field_and_names_a_port() {
    use crate::proxy_workload::proxy_workload_from_file;
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, extra: serde_json::Value| -> String {
        let mut body = serde_json::json!({
            "workload": "web", "workload_uid": 4242, "broker_uid": 4343,
            "listen": "127.0.0.1:18443", "ca_out": "/opt/ccsd-x/ca.pem",
            "upstream_ca": "/opt/ccsd-y/up.pem", "path": "/app/key",
            "adapter": "github", "auth_header": "authorization",
            "methods": ["GET"], "allowed_destinations": ["api.example.test:443"],
        });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let p = dir.path().join(name);
        std::fs::write(&p, body.to_string()).unwrap();
        p.display().to_string()
    };
    let ok = proxy_workload_from_file(&write("ok.json", serde_json::json!({}))).unwrap();
    assert_eq!(ok.service_id(), workload_service_id("web"));
    for (extra, word) in [
        (serde_json::json!({"secret": "x"}), "unknown field"),
        (serde_json::json!({"token": "x"}), "unknown field"),
        (serde_json::json!({"listen": "127.0.0.1:0"}), "not 0"),
        (serde_json::json!({"broker_uid": 0}), "root"),
        (serde_json::json!({"ca_out": "relative.pem"}), "absolute"),
        (serde_json::json!({"methods": []}), "methods"),
    ] {
        let err = proxy_workload_from_file(&write("bad.json", extra)).unwrap_err();
        assert!(err.contains(word), "{err}");
    }
}

/// True when `secret` is in the process's argument vector or environment. The
/// check the end-to-end test runs on the real supervised proxy.
fn process_leaks(pid: u32, secret: &str) -> bool {
    ["cmdline", "environ"].iter().any(|f| {
        std::fs::read(format!("/proc/{pid}/{f}"))
            .map(|b| b.windows(secret.len()).any(|w| w == secret.as_bytes()))
            .unwrap_or(false)
    })
}

#[test]
fn defeat_run_a_secret_in_an_argument_is_caught_by_the_process_check() {
    const SECRET: &str = "SYNTHETIC-TOKEN-argument-leak-9d1";
    let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 600 & wait", "fake", "--secret", SECRET])
        .env_clear()
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        process_leaks(child.id(), SECRET),
        "the check misses a secret in argv"
    );
    let _ = child.kill();
    let _ = child.wait();
    // And it finds nothing in a proxy built by the real argument builder.
    let f = fixture(
        "leak",
        "exec sleep 600",
        vec![Target::Proxy(proxy_workload("web", 4242))],
    );
    f.sup
        .bound(4242, workload_service_id("web"), [1; 16], [2; 16]);
    let pid = f.running("web");
    f.argv(pid);
    assert!(!process_leaks(pid, SECRET));
}
