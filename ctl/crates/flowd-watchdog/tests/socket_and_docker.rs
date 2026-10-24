//! The socket protocol end to end, and one real-docker expiry: a `sleep`
//! container armed with a short deadline, no flowd anywhere, stopped and
//! removed by the watchdog alone, with detect and confirm times recorded.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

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
        forge_test_skip::skipping!("no docker on this host");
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
        forge_test_skip::skipping!(
            "cannot start alpine:3: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        return;
    }
    let container_id = String::from_utf8_lossy(&run.stdout).trim().to_string();

    // `watchdog-docker-test-settle-budget`: every budget below is derived
    // from the watchdog's own configured timings plus a bounded allowance
    // for docker calls, measured against this daemon rather than assumed. On
    // a daemon shared with other agents' CI runs a `docker inspect` has been
    // observed to take seconds; a flat 20-second settle budget and flat
    // 1.5 s / 10.5 s milestone budgets then failed a watchdog that
    // terminated the container correctly every time.
    //
    // `flaky-ci-tests-cdp-timeout-and-watchdog-timing`: that allowance was
    // still taken once, from one probe made while the daemon was idle, before
    // the lease even ran out. The enforcement it bounds runs later, about
    // sixteen docker calls long, and on 24 October 2026 the daemon was busy
    // by then: a probe of 10 ms set the 5 s floor, enforcement took more than
    // 15 s, and the run failed with the entry still `Expired`. The allowance
    // is now the slowest docker call seen so far, re-measured every second
    // while the watchdog works, so the budget follows the daemon's real
    // latency. It never shrinks below 5 s and never grows past 90 s.
    let probe_started = Instant::now();
    let probe = Command::new("docker")
        .args(["inspect", "--format", "{{.State.Status}}", &container_id])
        .output()
        .unwrap();
    let docker_call = probe_started.elapsed();
    assert!(probe.status.success(), "{probe:?}");
    // One enforcement is a bounded number of docker calls: `DockerRuntime`
    // lists its targets before each of stop, kill and remove, probes once,
    // and may loop remove+probe inside the confirm window: about ten calls,
    // sixteen with that loop. Sixteen calls' worth of slack, never less than
    // five seconds and never more than ninety: a bounded allowance, not an
    // open budget.
    let allowance_for = |slowest_call: Duration| {
        (slowest_call * 16).clamp(Duration::from_secs(5), Duration::from_secs(90))
    };
    let mut slowest_call = docker_call;
    if docker_call > Duration::from_secs(5) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &container_id])
            .output();
        forge_test_skip::skipping!(
            "docker is contended (one inspect took {:?}); the watchdog's timing \
             cannot be judged against a daemon this slow",
            docker_call
        );
        return;
    }
    // The budgets below are the production windows plus the docker
    // allowance, so a watchdog that is slow for a reason other than a slow
    // daemon still fails them. The watchdog itself gets a confirm window
    // sized for a loaded host: with the production 5 s window, one run on
    // 24 October 2026 (ctl-lane-coverage) ended `Degraded` after 10.4 s with
    // the container "still present", because each docker call in the confirm
    // loop took seconds. The loop leaves as soon as absence is confirmed, so
    // the larger window costs nothing on an idle host.
    let timings = Timings::default();
    let watchdog_timings = Timings {
        confirm: timings.confirm + Duration::from_secs(60),
        ..timings
    };
    let lease_secs = 2u64;
    let tick = Duration::from_millis(250);

    let core = Arc::new(Core::new(
        Registry::open(&dir.path().join("registry.json")).unwrap(),
        Arc::new(DockerRuntime) as Arc<dyn Runtime>,
        "t".into(),
        watchdog_timings,
    ));
    let lease_until = flowd_watchdog::now_secs() + lease_secs;
    let armed = core.handle(Request::Arm {
        attempt_id: attempt.clone(),
        runtime_name: name.clone(),
        runtime_identity: Some(container_id.clone()),
        max_deadline: lease_until,
    });
    assert_eq!(armed, Response::Armed { lease_until });
    let _ticker = flowd_watchdog::server::start_ticker(Arc::clone(&core), tick);

    // sleep ignores SIGTERM, so this exercises the full stop(grace) → kill →
    // rm → confirm path. The settle budget is the lease, one tick to notice
    // it, the configured grace and confirm windows, and the docker allowance.
    let fixed_budget = Duration::from_secs(lease_secs) + tick * 2 + timings.grace + timings.confirm;
    let waiting_since = Instant::now();
    let mut next_sample = waiting_since + Duration::from_secs(1);
    let entry = loop {
        let entry = core.entry(&attempt).unwrap();
        if !matches!(entry.status, EntryStatus::Armed | EntryStatus::Expired) {
            break entry;
        }
        let settle_budget = fixed_budget + allowance_for(slowest_call);
        assert!(
            waiting_since.elapsed() < settle_budget,
            "watchdog did not settle within {settle_budget:?} (slowest docker call {slowest_call:?}): {entry:?}"
        );
        if Instant::now() >= next_sample {
            // Sample the daemon's latency now, while the watchdog is using it.
            let sampled = Instant::now();
            let _ = Command::new("docker")
                .args(["inspect", "--format", "{{.State.Status}}", &container_id])
                .output();
            slowest_call = slowest_call.max(sampled.elapsed());
            next_sample = Instant::now() + Duration::from_secs(1);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let after_started = Instant::now();
    let inspect = Command::new("docker")
        .args(["inspect", &name])
        .output()
        .unwrap();
    slowest_call = slowest_call.max(after_started.elapsed());
    let allowance = allowance_for(slowest_call);
    let _ = Command::new("docker")
        .args(["rm", "-f", &container_id])
        .output();
    assert_eq!(entry.status, EntryStatus::Terminated, "{entry:?}");
    assert!(!inspect.status.success(), "container must be gone");
    let detect = Duration::from_millis(entry.detect_ms.unwrap());
    let confirm = Duration::from_millis(entry.confirm_ms.unwrap());
    eprintln!(
        "watchdog real-docker timings: detect {detect:?}, stop+kill+confirm {confirm:?} \
         (first docker call {docker_call:?}, slowest {slowest_call:?}, allowance {allowance:?})"
    );
    // Detection is the ticker noticing the lease ran out: at most two ticks
    // late, plus the allowance for a starved thread on a loaded host.
    let detect_budget = tick * 2 + allowance;
    assert!(
        detect < detect_budget,
        "detect took {detect:?}, budget {detect_budget:?}"
    );
    // Confirmation is the stop grace, the kill, the removal and the probe:
    // the configured grace and confirm windows plus the docker allowance.
    let confirm_budget = timings.grace + timings.confirm + allowance;
    assert!(
        confirm < confirm_budget,
        "confirm took {confirm:?}, budget {confirm_budget:?}"
    );
}
