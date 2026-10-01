//! The socket protocol end to end, and one real-docker expiry: a `sleep`
//! container armed with a short deadline, no flowd anywhere, stopped and
//! removed by the watchdog alone, with detect and confirm times recorded.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flowd_watchdog::{
    Core, DockerRuntime, EntryStatus, FakeRuntime, Registry, Request, Response, Runtime, Timings,
    WatchdogClient,
};

fn short_dir() -> tempfile::TempDir {
    // Unix socket paths are limited to ~108 bytes.
    tempfile::Builder::new()
        .prefix("fwd")
        .tempdir_in("/tmp")
        .unwrap()
}

#[test]
fn arm_renew_disarm_status_over_the_socket() {
    let dir = short_dir();
    let socket = dir.path().join("wd.sock");
    let token_path = dir.path().join("wd.token");
    let token = flowd_watchdog::server::write_token(&token_path).unwrap();
    let runtime = Arc::new(FakeRuntime::new());
    let core = Arc::new(Core::new(
        Registry::open(&dir.path().join("registry.json")).unwrap(),
        Arc::clone(&runtime) as Arc<dyn Runtime>,
        token,
        Timings::instant(),
    ));
    let _server = flowd_watchdog::server::spawn(core, &socket, Duration::from_millis(50));
    let client = WatchdogClient::new(&socket, &token_path);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    let horizon = flowd_watchdog::now_secs() + 600;
    assert_eq!(
        client.arm("a", "flowd-t-a", None, horizon).unwrap(),
        horizon
    );
    assert_eq!(
        client.renew("a", horizon - 100, Some("cid")).unwrap(),
        horizon - 100
    );
    let err = client.renew("a", horizon + 1, None).unwrap_err();
    assert!(err.contains("beyond the admitted horizon"), "{err}");
    // A caller without the token file (the workload) cannot renew.
    let no_token = WatchdogClient::new(&socket, &dir.path().join("missing"));
    assert!(no_token.renew("a", horizon, None).is_err());
    let forged = no_token.call(&Request::Renew {
        attempt_id: "a".into(),
        lease_until: horizon,
        token: "forged".into(),
        runtime_identity: None,
    });
    assert!(matches!(forged, Ok(Response::Refused { .. })));

    let report = client.status().unwrap();
    assert_eq!(report.entries.len(), 1);
    assert_eq!(report.entries[0].runtime_identity.as_deref(), Some("cid"));
    assert!(!report.degraded);
    assert!(client.disarm("a", true).unwrap());
    assert_eq!(
        client.status().unwrap().entries[0].status,
        EntryStatus::Disarmed
    );
    // Malformed input is answered, not dropped.
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    use std::io::{Read, Write};
    stream.write_all(b"not json").unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    assert!(raw.contains("malformed request"), "{raw}");
}

fn docker_ok() -> bool {
    Command::new("docker")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn real_docker_sleep_container_is_stopped_and_removed_without_flowd() {
    if !docker_ok() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let dir = short_dir();
    let attempt = format!("wdtest-{}", std::process::id());
    let name = format!("flowd-wdtest-{attempt}");
    // The watchdog's own container, created here, labelled like flowd would.
    let run = Command::new("docker")
        .args([
            "run",
            "-d",
            "--rm",
            "--name",
            &name,
            "--label",
            &format!("flowd.attempt={attempt}"),
            "alpine:3",
            "sleep",
            "600",
        ])
        .output()
        .unwrap();
    if !run.status.success() {
        eprintln!(
            "skipping: cannot start alpine:3: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        return;
    }
    let container_id = String::from_utf8_lossy(&run.stdout).trim().to_string();

    let core = Arc::new(Core::new(
        Registry::open(&dir.path().join("registry.json")).unwrap(),
        Arc::new(DockerRuntime) as Arc<dyn Runtime>,
        "t".into(),
        Timings::default(),
    ));
    let lease_until = flowd_watchdog::now_secs() + 2;
    let armed = core.handle(Request::Arm {
        attempt_id: attempt.clone(),
        runtime_name: name.clone(),
        runtime_identity: Some(container_id.clone()),
        max_deadline: lease_until,
    });
    assert_eq!(armed, Response::Armed { lease_until });
    let _ticker =
        flowd_watchdog::server::start_ticker(Arc::clone(&core), Duration::from_millis(250));

    // sleep ignores SIGTERM, so this exercises the full stop(5 s) → kill →
    // rm → confirm path: expected well inside grace + confirm + detect.
    let budget = Instant::now() + Duration::from_secs(20);
    let entry = loop {
        let entry = core.entry(&attempt).unwrap();
        if !matches!(entry.status, EntryStatus::Armed | EntryStatus::Expired) {
            break entry;
        }
        assert!(
            Instant::now() < budget,
            "watchdog did not settle: {entry:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let inspect = Command::new("docker")
        .args(["inspect", &name])
        .output()
        .unwrap();
    let _ = Command::new("docker")
        .args(["rm", "-f", &container_id])
        .output();
    assert_eq!(entry.status, EntryStatus::Terminated, "{entry:?}");
    assert!(!inspect.status.success(), "container must be gone");
    let detect = entry.detect_ms.unwrap();
    let confirm = entry.confirm_ms.unwrap();
    eprintln!("watchdog real-docker timings: detect {detect} ms, stop+kill+confirm {confirm} ms");
    assert!(detect < 1_500, "detect took {detect} ms");
    assert!(confirm < 10_500, "confirm took {confirm} ms");
}
