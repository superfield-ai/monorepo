//! The monitor supervisor against stand-in processes (`/bin/sh`). The real
//! `ccsd-monitor` binary is in `tests/monitor_process.rs`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;

fn spec(source: &str) -> MonitorSpec {
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    MonitorSpec {
        source: source.into(),
        uid,
        gid: None,
        kind: SourceKind::File,
        path: "/nonexistent".into(),
        fingerprint_key_file: "/nonexistent".into(),
        known_secrets_file: None,
        poll_ms: 100,
    }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(300);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Harness {
    sup: MonitorSupervisor,
    downs: Arc<AtomicUsize>,
}

fn run(script: &str, backoff: Duration, defeat: Defeat) -> Harness {
    let downs = Arc::new(AtomicUsize::new(0));
    let d = Arc::clone(&downs);
    let sup = MonitorSupervisor::start_for_test(
        "/nonexistent.sock".into(),
        ChildCommand {
            program: "/bin/sh".into(),
            leading: vec!["-c".into(), script.into(), "monitor".into()],
        },
        vec![spec("agent-log")],
        backoff,
        Arc::new(move |s: &MonitorSpec| {
            assert_eq!(s.source, "agent-log");
            d.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|_: &str| {}),
        defeat,
    )
    .unwrap();
    Harness { sup, downs }
}

fn pid(h: &Harness) -> u32 {
    wait_for("a running monitor", || {
        h.sup.status("agent-log").unwrap().pid.is_some()
    });
    h.sup.status("agent-log").unwrap().pid.unwrap()
}

#[test]
fn a_monitor_killed_by_exact_pid_is_reported_down_at_once_and_started_again() {
    let h = run(
        "exec sleep 600",
        Duration::from_millis(300),
        Defeat::default(),
    );
    let first = pid(&h);
    assert_eq!(h.downs.load(Ordering::SeqCst), 0);
    // SAFETY: kill on the pid of the process this supervisor started.
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    wait_for("the down report", || h.downs.load(Ordering::SeqCst) == 1);
    // Reported before the restart, which waits out the backoff.
    assert_eq!(h.sup.status("agent-log").unwrap().pid, None);
    wait_for("a second start", || {
        h.sup.status("agent-log").unwrap().starts == 2
    });
    let second = pid(&h);
    assert_ne!(first, second);
    assert_eq!(h.sup.status("agent-log").unwrap().exits, 1);
    h.sup.stop();
}

#[test]
fn a_monitor_that_exits_by_itself_is_also_reported_and_restarted() {
    let h = run("exit 3", Duration::from_millis(20), Defeat::default());
    wait_for("three restarts", || {
        h.sup.status("agent-log").unwrap().starts >= 3
    });
    assert!(h.downs.load(Ordering::SeqCst) >= 2);
    h.sup.stop();
}

#[test]
fn defeat_run_without_the_down_report_a_killed_monitor_is_never_reported() {
    let h = run(
        "exec sleep 600",
        Duration::from_millis(300),
        Defeat {
            no_down_report: true,
        },
    );
    let first = pid(&h);
    // SAFETY: kill on the pid of the process this supervisor started.
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    wait_for("a second start", || {
        h.sup.status("agent-log").unwrap().starts == 2
    });
    assert_eq!(
        h.downs.load(Ordering::SeqCst),
        0,
        "nothing told core the source was unavailable"
    );
    h.sup.stop();
}

#[test]
fn stopping_the_supervisor_ends_the_monitor_and_starts_no_other() {
    let h = run(
        "exec sleep 600",
        Duration::from_millis(20),
        Defeat::default(),
    );
    let p = pid(&h);
    h.sup.stop();
    assert_eq!(h.sup.status("agent-log").unwrap().pid, None);
    // The pid is gone, or at least is not our monitor's process any more.
    wait_for("the monitor to end", || {
        // SAFETY: signal 0 only checks existence.
        unsafe { libc::kill(p as i32, 0) != 0 }
    });
    assert_eq!(h.sup.status("agent-log").unwrap().starts, 1);
}

#[test]
fn a_monitor_uid_the_daemon_cannot_start_refuses_by_name() {
    let mut s = spec("agent-log");
    s.uid = 1;
    let err = MonitorSupervisor::start(
        "/s".into(),
        PathBuf::from("/bin/true").into(),
        vec![s],
        Duration::from_millis(10),
        Arc::new(|_| {}),
        Arc::new(|_| {}),
    )
    .err()
    .expect("refused");
    assert_eq!(err.0, "agent-log");
}
