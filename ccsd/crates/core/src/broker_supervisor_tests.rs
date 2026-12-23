//! The broker supervisor with a stand-in broker (feature
//! `ccsd-daemon-supervises-pg-broker`).
//!
//! REAL: the supervisor's threads, fork and exec, the pre-exec step and the
//! kernel's process lifecycle. FIXTURE: the broker is `/bin/sh` running a
//! script that writes its argv to a file and sleeps, so these tests check
//! which processes run with which flags, not Postgres. The real
//! `ccsd-pg-broker` under the real `ccsd` daemon is in
//! `tests/daemon_runtime.rs`.
//!
//! - `the_launch_path_is_the_least_privilege_one_and_refuses_by_name`
//! - `this_process_cannot_start_a_broker_under_another_uid_without_the_capabilities`
//! - `a_broker_starts_only_after_its_workload_is_bound_and_restarts_on_exit`
//! - `a_new_session_replaces_the_running_broker`
//! - `stop_ends_every_broker`
//! - `defeat_run_without_restart_a_killed_broker_stays_down`
//! - `a_restarted_broker_reuses_only_a_dead_endpoint_socket`
//! - `a_proxy_gets_its_commands_leading_arguments_before_its_own`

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

struct Fixture {
    dir: tempfile::TempDir,
    sup: Supervisor,
    lines: Arc<Mutex<Vec<String>>>,
}

fn workload(name: &str, uid: u32) -> WorkloadBroker {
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
        scopes: BTreeSet::from(["connect".to_string()]),
        upstream_tls_ca: None,
        upstream_tls_name: None,
        channel_binding: None,
        fastenv_service: None,
    }
}

fn fixture(tag: &str, defeat: Defeat) -> Fixture {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(&format!("ccsd-sup-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    // `$0` is the name after the script; the broker's flags follow it.
    let script = format!(
        "printf '%s\\n' \"$@\" > '{}/args.'$$; exec sleep 600",
        dir.path().display()
    );
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let sup = Supervisor::start_for_test(
        PathBuf::from("/core.sock"),
        ChildCommand {
            program: "/bin/sh".into(),
            leading: vec!["-c".into(), script.into(), "fake-broker".into()],
        },
        vec![workload("app", 4242), workload("other", 4343)],
        Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_owned())),
        defeat,
    )
    .unwrap();
    Fixture { dir, sup, lines }
}

impl Fixture {
    fn args_of(&self, pid: u32) -> Vec<String> {
        let p = self.dir.path().join(format!("args.{pid}"));
        wait_for("the broker's argv file", || {
            std::fs::read_to_string(&p).is_ok_and(|s| s.contains("--role"))
        });
        std::fs::read_to_string(&p)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn running(&self, name: &str) -> u32 {
        let mut pid = None;
        wait_for("a running broker", || {
            pid = self.sup.status(name).unwrap().pid;
            pid.is_some()
        });
        pid.unwrap()
    }
}

#[test]
fn the_launch_path_is_the_least_privilege_one_and_refuses_by_name() {
    assert_eq!(
        launch_path_for(1000, None, 1000, false),
        Ok(LaunchPath::SameUid)
    );
    // Holding the capabilities changes nothing when the UID is already right.
    assert_eq!(
        launch_path_for(1000, None, 1000, true),
        Ok(LaunchPath::SameUid)
    );
    let r = launch_path_for(4242, Some(4242), 1000, false).unwrap_err();
    assert_eq!(
        r,
        LaunchRefusal::NoSetUidCapability {
            broker_uid: 4242,
            daemon_uid: 1000
        }
    );
    let text = r.to_string();
    for word in ["4242", "1000", "CAP_SETUID", "CAP_SETGID"] {
        assert!(text.contains(word), "{text:?} does not name {word}");
    }
    assert_eq!(
        launch_path_for(4242, None, 1000, true),
        Err(LaunchRefusal::NoBrokerGid { broker_uid: 4242 })
    );
    assert_eq!(
        launch_path_for(4242, Some(0), 1000, true),
        Err(LaunchRefusal::NoBrokerGid { broker_uid: 4242 })
    );
    assert_eq!(
        launch_path_for(4242, Some(4242), 1000, true),
        Ok(LaunchPath::SetUid { gid: 4242 })
    );
    assert_eq!(
        launch_path_for(0, Some(1), 0, true),
        Err(LaunchRefusal::RootBroker)
    );
}

#[test]
fn this_process_cannot_start_a_broker_under_another_uid_without_the_capabilities() {
    let other = if me() == 4242 { 4243 } else { 4242 };
    let can = has_capability(CAP_SETUID) && has_capability(CAP_SETGID);
    match launch_path(other, Some(other)) {
        Ok(LaunchPath::SetUid { gid }) => assert!(can && gid == other),
        Err(LaunchRefusal::NoSetUidCapability {
            broker_uid,
            daemon_uid,
        }) => {
            assert!(!can);
            assert_eq!((broker_uid, daemon_uid), (other, me()));
        }
        r => panic!("unexpected {r:?}"),
    }
    let mut w = workload("app", 4242);
    w.broker_uid = other;
    w.broker_gid = Some(other);
    let r = Supervisor::start(
        PathBuf::from("/core.sock"),
        PathBuf::from("/bin/false").into(),
        vec![w],
        Arc::new(|_: &str| {}),
    );
    assert_eq!(r.is_ok(), can);
    if let Err((name, _)) = r {
        assert_eq!(name, "app");
    }
}

#[test]
fn a_broker_starts_only_after_its_workload_is_bound_and_restarts_on_exit() {
    let f = fixture("restart", Defeat::default());
    let app = workload_service_id("app");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.sup.status("app").unwrap(), Status::default());
    // Another principal's session for the same service starts nothing, and
    // nor does an unconfigured service.
    assert!(!f.sup.bound(4343, app, [1; 16], [2; 16]));
    assert!(!f
        .sup
        .bound(4242, workload_service_id("nobody"), [1; 16], [2; 16]));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(f.sup.status("app").unwrap().starts, 0);

    assert!(f.sup.bound(4242, app, [1; 16], [2; 16]));
    let pid = f.running("app");
    let args = f.args_of(pid);
    let flag = |k: &str| {
        let i = args
            .iter()
            .position(|a| a == k)
            .unwrap_or_else(|| panic!("no {k}: {args:?}"));
        args[i + 1].clone()
    };
    assert_eq!(flag("--session-id"), hex::encode([1u8; 16]));
    assert_eq!(flag("--incarnation-id"), hex::encode([2u8; 16]));
    assert_eq!(flag("--broker-uid"), me().to_string());
    assert_eq!(flag("--core-socket"), "/core.sock");
    assert_eq!(flag("--role"), "app");
    assert_eq!(flag("--scope"), "connect");
    assert_eq!(
        f.sup.status("other").unwrap().starts,
        0,
        "only the bound workload starts"
    );

    // SAFETY: SIGKILL to the broker this supervisor started.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for("a restart", || {
        let s = f.sup.status("app").unwrap();
        s.starts == 2 && s.pid.is_some_and(|p| p != pid)
    });
    let again = f.sup.status("app").unwrap();
    assert_eq!(
        again.session,
        Some([1; 16]),
        "the restart serves the same session"
    );
    let log = f.lines.lock().unwrap().join("\n");
    assert!(
        log.contains("exited") && log.contains("restarting"),
        "{log}"
    );
}

#[test]
fn a_new_session_replaces_the_running_broker() {
    let f = fixture("replace", Defeat::default());
    let app = workload_service_id("app");
    f.sup.bound(4242, app, [1; 16], [2; 16]);
    let first = f.running("app");
    f.sup.bound(4242, app, [3; 16], [4; 16]);
    wait_for("the replacement", || {
        let s = f.sup.status("app").unwrap();
        s.session == Some([3; 16]) && s.pid.is_some_and(|p| p != first)
    });
    wait_for("the first broker to end", || !alive(first));
    let second = f.sup.status("app").unwrap().pid.unwrap();
    let args = f.args_of(second);
    assert!(args.contains(&hex::encode([3u8; 16])), "{args:?}");
}

#[test]
fn stop_ends_every_broker() {
    let f = fixture("stop", Defeat::default());
    f.sup
        .bound(4242, workload_service_id("app"), [1; 16], [2; 16]);
    f.sup
        .bound(4343, workload_service_id("other"), [5; 16], [6; 16]);
    let a = f.running("app");
    let b = f.running("other");
    f.sup.stop();
    assert!(!alive(a) && !alive(b), "a broker outlived the supervisor");
}

#[test]
fn defeat_run_without_restart_a_killed_broker_stays_down() {
    let f = fixture("defeat", Defeat { no_restart: true });
    f.sup
        .bound(4242, workload_service_id("app"), [1; 16], [2; 16]);
    let pid = f.running("app");
    // SAFETY: SIGKILL to the broker this supervisor started.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for("the exit to be seen", || {
        f.sup.status("app").unwrap().pid.is_none()
    });
    std::thread::sleep(RESTART_BACKOFF_MIN * 4);
    let s = f.sup.status("app").unwrap();
    // The restart test's assertion fails here: nothing started again.
    assert_eq!((s.starts, s.pid), (1, None));
}

#[test]
fn a_restarted_broker_reuses_only_a_dead_endpoint_socket() {
    use crate::pg_broker::remove_dead_socket;
    let f = fixture("sock", Defeat::default());
    // A socket nothing listens on: a killed broker's endpoint.
    let dead = f.dir.path().join(".s.PGSQL.1");
    drop(std::os::unix::net::UnixListener::bind(&dead).unwrap());
    assert!(dead.exists());
    remove_dead_socket(&dead);
    assert!(
        !dead.exists(),
        "a dead endpoint stays and the restart cannot bind"
    );
    // A live broker's endpoint, a plain file and a symlink stay.
    let live = f.dir.path().join(".s.PGSQL.2");
    let _l = std::os::unix::net::UnixListener::bind(&live).unwrap();
    remove_dead_socket(&live);
    assert!(live.exists());
    let file = f.dir.path().join(".s.PGSQL.3");
    std::fs::write(&file, b"x").unwrap();
    remove_dead_socket(&file);
    assert!(file.exists());
    let link = f.dir.path().join(".s.PGSQL.4");
    let target = f.dir.path().join(".s.PGSQL.5");
    drop(std::os::unix::net::UnixListener::bind(&target).unwrap());
    std::os::unix::fs::symlink(&target, &link).unwrap();
    remove_dead_socket(&link);
    assert!(
        std::fs::symlink_metadata(&link).is_ok(),
        "a symlink was followed"
    );
}

#[test]
fn a_fastenv_workload_is_named_by_fastenv_s_own_service_id_and_only_by_it() {
    // The derivation repeated here is fastenv's own.
    for label in ["render", "app", "a-b_c.d"] {
        assert_eq!(
            fastenv_service_id(label),
            fastenv::activation::service_id_bytes(label),
            "{label}"
        );
    }
    let mut w = workload("app", 4242);
    assert_eq!(w.service_id(), workload_service_id("app"));
    w.fastenv_service = Some("render".into());
    assert_eq!(w.service_id(), fastenv_service_id("render"));
    assert_ne!(w.service_id(), workload_service_id("app"));
}

/// The proxy's command is its program, its leading arguments in order, and
/// then exactly the proxy's own arguments. The broker's command is another
/// one, and nothing of it reaches the proxy.
#[test]
fn a_proxy_gets_its_commands_leading_arguments_before_its_own() {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("ccsd-sup-proxy-arg-")
        .tempdir_in(&base)
        .unwrap();
    // The record is renamed into place, so a reader sees all of it.
    let script = format!(
        "printf '%s\\n' \"$0\" \"$@\" > '{0}/part'; mv '{0}/part' '{0}/args'; exec sleep 600",
        dir.path().display()
    );
    let w = ProxyWorkload {
        workload: "web".into(),
        workload_uid: 4242,
        broker_uid: me(),
        broker_gid: None,
        listen: "127.0.0.1:18443".parse().unwrap(),
        ca_out: "/opt/ca.pem".into(),
        upstream_ca: "/opt/up.pem".into(),
        path: "/app/key".into(),
        adapter: "github".into(),
        auth_header: "authorization".into(),
        auth_prefix: None,
        methods: vec!["GET".into()],
        allowed_destinations: BTreeSet::from(["api.example.test:443".to_string()]),
        scopes: BTreeSet::new(),
        max_body: None,
        read_deadline_ms: None,
        monitor_socket: None,
        fastenv_service: None,
        #[cfg(feature = "test-plaintext-upstream")]
        test_pin_upstream: None,
    };
    let sup = Supervisor::start_targets(
        PathBuf::from("/core.sock"),
        Programs {
            pg_broker: ChildCommand {
                program: "/bin/false".into(),
                leading: vec!["pg-broker".into()],
            },
            proxy: ChildCommand {
                program: "/bin/sh".into(),
                leading: ["-c", &script, "cred", "proxy; two words"]
                    .map(OsString::from)
                    .to_vec(),
            },
        },
        vec![Target::Proxy(w)],
        Arc::new(|_: &str| {}),
    )
    .unwrap();
    assert!(sup.bound(4242, workload_service_id("web"), [1; 16], [2; 16]));
    let record = dir.path().join("args");
    wait_for("the proxy's argument list", || record.exists());
    let got = std::fs::read_to_string(&record).unwrap();
    let uid = me().to_string();
    let (session, incarnation) = (hex::encode([1u8; 16]), hex::encode([2u8; 16]));
    assert_eq!(
        got.lines().collect::<Vec<_>>(),
        [
            "cred",
            "proxy; two words",
            "--core-socket",
            "/core.sock",
            "--broker-uid",
            &uid,
            "--session-id",
            &session,
            "--incarnation-id",
            &incarnation,
            "--listen",
            "127.0.0.1:18443",
            "--ca-out",
            "/opt/ca.pem",
            "--upstream-ca",
            "/opt/up.pem",
            "--path",
            "/app/key",
            "--adapter",
            "github",
            "--auth-header",
            "authorization",
            "--method",
            "GET",
            "--allow-destination",
            "api.example.test:443",
        ]
    );
}
