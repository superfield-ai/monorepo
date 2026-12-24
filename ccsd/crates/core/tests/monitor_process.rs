//! The leak monitor as a real process the daemon starts (feature
//! `ccsd-m4-monitor-process-and-incident-wire`, ADR 0006).
//!
//! Every test here starts the real `ccsd` binary with `--monitor`, which starts
//! the real `ccsd-monitor` binary, and talks to the daemon only over its Unix
//! socket. The monitored source is a real file this test appends to, read
//! through the file source adapter. Nothing builds a `Runtime` in this process.
//!
//! What is fixture. The log file is this test's: no real agent, container
//! runtime or capture writes it. Every "credential" is a synthetic marker or a
//! synthetic vendor-shaped token, and no provider is involved, so provider
//! revocation stays `Unsupported`. The monitor runs as this process's own UID,
//! which is also the daemon's, the administrator's and the responder's, so a
//! second UID is never exercised here: the non-responder rules are proven in
//! `monitor_wire_tests.rs` with distinct UIDs against the real wire handler.
//! This is developer-host (advisory) evidence. It proves no containment, no
//! profile and no hardened claim.
//!
//! - `the_daemon_starts_the_monitor_and_a_kill_pauses_new_sessions_until_it_is_back`:
//!   the monitor reports its source healthy, a session activates, `kill -9` of
//!   the monitor by its exact PID makes the daemon report the source
//!   unavailable, a new session is refused (`SourcePaused`), and the restarted
//!   monitor lifts the pause.
//! - `a_leak_found_before_a_kill_is_stored_once_and_the_restart_resumes_from_cores_cursor`:
//!   an incident is found, stored and frozen-sourced, the monitor is killed, a
//!   second leak is appended, and the restarted monitor opens at core's cursor
//!   (read off its own log line) and stores only the new incident.
//! - `an_attributable_leak_denies_its_lease_and_the_responder_reads_the_rotation_work`:
//!   a monitor restarted with a known secret finds it, core denies the lease,
//!   and `rotation_work`, `incident_report` and `frozen_sources` over the wire
//!   say so, with the fingerprint shown to the responder.
//! - `defeat_run_a_monitor_that_cannot_run_leaves_new_sessions_refused`: the
//!   same daemon with a monitor program that exits at once. The mandatory
//!   source never reports healthy, so no session ever activates.
//! - `without_a_monitor_flag_no_source_is_registered_and_no_monitor_runs`.
//!
//! Not proven here: a monitor under a UID other than the daemon's, a kill
//! between the incident store and the cursor record (that crash is
//! `tests/container_log_monitor.rs`), a daemon restart, and a real agent log.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::monitor_wire::PROVIDER_UNSUPPORTED;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const SCOPE: &str = "connect";
const DESTINATION: &str = "127.0.0.1:9";
const SOURCE: &str = "agent-log";
const SECRET: &str = "SYNTHETIC-STATIC-KEY-7f3a91c2d4e6b8a05c1f-do-not-leak";

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn private_file(path: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

fn append(path: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
    f.sync_all().unwrap();
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---- the ccsd process -------------------------------------------------------

struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(socket: &Path, args: &[String]) -> Ccsd {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(socket)
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(Duration::from_secs(300)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start: {}", stderr.lock().unwrap());
        }
        Ccsd {
            child,
            socket: socket.to_path_buf(),
            stderr,
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id,
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    fn ok(&self, message: Message) -> Message {
        let reply = self.call(message);
        assert!(
            !matches!(reply, Message::RuntimeRefused { .. } | Message::Error(_)),
            "refused: {reply:?}"
        );
        reply
    }

    /// The pid of monitor start number `n`, from ccsd's own log.
    fn monitor_pid(&self, n: u64) -> u32 {
        let want = format!("(start {n})");
        wait_for(&format!("monitor start {n}"), 30, || {
            self.stderr()
                .lines()
                .find(|l| l.contains("started pid") && l.contains(&want))
                .and_then(|l| l.split("started pid ").nth(1))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|p| p.parse().ok())
        })
    }

    fn sources_healthy(&self) -> bool {
        match self.ok(Message::CheckSourcesHealthy) {
            Message::SourcesHealthStatus { healthy, .. } => healthy,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn stop(mut self) -> String {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        self.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        self.stderr()
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ---- the deployment ---------------------------------------------------------

struct Deploy {
    _store: tempfile::TempDir,
    _sock: tempfile::TempDir,
    conf: tempfile::TempDir,
    log: PathBuf,
    ccsd: Ccsd,
    seq: u8,
}

/// A created store with a policy that lets this UID open sessions, a log file,
/// and `ccsd` started with one monitor for it.
fn deploy(extra: &[String], monitor_bin: Option<&Path>) -> Deploy {
    let store = private_dir();
    let sock = private_dir();
    let conf = private_dir();
    let log = conf.path().join("agent.log");
    private_file(&log, "start of the agent log\n");
    let key = conf.path().join("fingerprint.key");
    private_file(&key, &hex(&[0x5a; 32]));
    let known = conf.path().join("known.json");
    private_file(&known, "[]");
    let spec = conf.path().join("monitor.json");
    private_file(
        &spec,
        &serde_json::json!({
            "source": SOURCE,
            "uid": me(),
            "kind": "file",
            "path": log,
            "fingerprint_key_file": key,
            "known_secrets_file": known,
            "poll_ms": 50,
        })
        .to_string(),
    );
    let uid = me().to_string();
    let mut args: Vec<String> = vec![
        "--allow-uid".into(),
        uid.clone(),
        "--test-software-seal".into(),
        "--store".into(),
        store.path().display().to_string(),
        "--create-store".into(),
        "--admin".into(),
        uid.clone(),
        "--responder".into(),
        uid.clone(),
        "--pg-broker".into(),
        format!("{uid}={PROVIDER}"),
        "--monitor".into(),
        spec.display().to_string(),
        "--monitor-restart-ms".into(),
        "2000".into(),
    ];
    if let Some(b) = monitor_bin {
        args.extend(["--monitor-bin".into(), b.display().to_string()]);
    } else {
        args.extend([
            "--monitor-bin".into(),
            (&*std::env::var("CARGO_BIN_EXE_ccsd-monitor").unwrap().leak()).into(),
        ]);
    }
    args.extend(extra.iter().cloned());
    let ccsd = Ccsd::start(&sock.path().join("core.sock"), &args);
    let store_id = {
        let err = ccsd.stderr();
        let id = err
            .lines()
            .find(|l| l.contains("created store"))
            .and_then(|l| l.rsplit(' ').next())
            .unwrap()
            .to_string();
        let mut out = [0u8; 16];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    };
    let rule = Rule {
        id: "app-db".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Authorize]),
            uids: BTreeSet::from([me()]),
            paths: BTreeSet::from(["/app/**".to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints: Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(BTreeSet::from([SCOPE.to_string()])),
            destinations: Some(BTreeSet::from([DESTINATION.to_string()])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    };
    let policy = Policy {
        store_id,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![rule],
        sources: Default::default(),
    };
    ccsd.ok(Message::PolicyApply {
        policy: policy.encode(),
    });
    ccsd.ok(Message::VaultInit);
    ccsd.ok(Message::VaultImport {
        owner_uid: me(),
        path: PATH.into(),
        tier: 1,
        provider: PROVIDER.into(),
        material: b"unused-fixture-secret".to_vec(),
    });
    Deploy {
        _store: store,
        _sock: sock,
        conf,
        log,
        ccsd,
        seq: 0,
    }
}

/// How a session attempt ended.
#[derive(Debug)]
enum Attempt {
    Bound([u8; 16]),
    Refused(String),
}

impl Deploy {
    /// Prepares and binds one new session of this UID. Prepare is never gated,
    /// because a prepared session is inactive: the gate is on the bind.
    fn open_session(&mut self) -> Attempt {
        self.seq += 1;
        let (service, incarnation, nonce, digest) = (
            [self.seq; 16],
            [100 + self.seq; 16],
            [50 + self.seq; 16],
            [8; 32],
        );
        let session = match self.ccsd.ok(Message::SessionPrepare {
            service_id: service,
            incarnation_id: incarnation,
            nonce,
            digest,
            job_deadline: None,
            path: PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![SCOPE.into()],
            destination: Some(DESTINATION.into()),
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        }) {
            Message::SessionPrepared { session_id } => session_id,
            other => panic!("prepare: {other:?}"),
        };
        match self.ccsd.call(Message::SessionBind {
            session_id: session,
            service_id: service,
            incarnation_id: incarnation,
            nonce,
            digest,
            observed_at: now(),
        }) {
            Message::RuntimeRefused { reason, .. } => Attempt::Refused(reason),
            Message::ControlOk => Attempt::Bound(session),
            other => panic!("bind: {other:?}"),
        }
    }

    fn report(&self) -> Vec<ccsd_protocol::monitor_wire::IncidentViewWire> {
        match self.ccsd.ok(Message::IncidentReportRequest) {
            Message::IncidentReport { incidents } => incidents,
            other => panic!("report: {other:?}"),
        }
    }

    fn wait_healthy(&self) {
        wait_for("the source to report healthy", 30, || {
            self.ccsd.sources_healthy().then_some(())
        });
    }
}

fn token(c: char) -> String {
    format!("ghp_{}", c.to_string().repeat(40))
}

fn kill9(pid: u32) {
    // SAFETY: kill on the exact pid the daemon logged for the monitor it started.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
}

// ---- the tests --------------------------------------------------------------

#[test]
fn the_daemon_starts_the_monitor_and_a_kill_pauses_new_sessions_until_it_is_back() {
    let mut d = deploy(&[], None);
    // Never reported yet or reported by now: the monitor is the only reporter.
    d.wait_healthy();
    let first = d.ccsd.monitor_pid(1);
    assert!(matches!(d.open_session(), Attempt::Bound(_)));

    // Kill the monitor by its exact pid. The daemon sees the exit and reports
    // the source unavailable, long before the 30-second health age, and the
    // restart is two seconds away.
    kill9(first);
    let refused = wait_for("a refused activation", 1, || match d.open_session() {
        Attempt::Refused(r) => Some(r),
        Attempt::Bound(_) => None,
    });
    assert!(refused.contains("SourcePaused"), "{refused}");
    assert!(!d.ccsd.sources_healthy());
    assert!(
        d.ccsd
            .stderr()
            .contains("is down: source reported unavailable"),
        "{}",
        d.ccsd.stderr()
    );

    // The restarted monitor is a new process and its healthy report lifts the pause.
    let second = d.ccsd.monitor_pid(2);
    assert_ne!(first, second);
    d.wait_healthy();
    assert!(matches!(d.open_session(), Attempt::Bound(_)));
    // The pause was not a freeze: nothing was found, so nothing is frozen.
    assert!(matches!(
        d.ccsd.ok(Message::FrozenSourcesRequest),
        Message::FrozenSources { sources } if sources.is_empty()
    ));
    let err = d.ccsd.stop();
    assert!(err.contains("store closed cleanly"), "{err}");
}

#[test]
fn a_leak_found_before_a_kill_is_stored_once_and_the_restart_resumes_from_cores_cursor() {
    let d = deploy(&[], None);
    d.wait_healthy();
    let first = d.ccsd.monitor_pid(1);
    append(&d.log, &format!("deploy log: {}\n", token('q')));
    let rows = wait_for("the first incident", 30, || {
        let r = d.report();
        (!r.is_empty()).then_some(r)
    });
    assert_eq!(rows.len(), 1);
    // An unattributed hit names no lease, so nothing is denied and the source freezes.
    assert_eq!(rows[0].lease, None);
    assert!(!rows[0].local_denied);
    assert_eq!(rows[0].provider, PROVIDER_UNSUPPORTED);
    // This UID is the monitor and the responder, so the fingerprint is shown.
    assert!(rows[0].fingerprint.is_some());
    assert!(matches!(
        d.ccsd.ok(Message::FrozenSourcesRequest),
        Message::FrozenSources { sources } if sources == vec![SOURCE.to_string()]
    ));
    let len_at_kill = std::fs::metadata(&d.log).unwrap().len();
    // Let the monitor move its cursor past the first incident before the kill.
    wait_for("the cursor to pass the incident", 30, || {
        std::thread::sleep(Duration::from_millis(100));
        d.ccsd
            .stderr()
            .contains("1 finding(s), 1 stored")
            .then_some(())
    });
    kill9(first);
    append(&d.log, &format!("second leak: {}\n", token('z')));
    let second = d.ccsd.monitor_pid(2);
    assert_ne!(first, second);
    let rows = wait_for("the second incident", 30, || {
        let r = d.report();
        (r.len() == 2).then_some(r)
    });
    // No duplicate of the first incident: two rows, two distinct positions.
    assert_ne!(rows[0].offset, rows[1].offset);
    // The restarted monitor opened at core's cursor, not at the start of the
    // file. A monitor that owned a cursor of its own would not have one.
    let err = d.ccsd.stderr();
    let opened: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("opened at generation"))
        .collect();
    assert_eq!(opened.len(), 2, "{err}");
    assert!(opened[0].ends_with("offset 0"), "{}", opened[0]);
    let off: u64 = opened[1].rsplit(' ').next().unwrap().parse().unwrap();
    assert!(
        off > 0 && off <= len_at_kill,
        "the restart opened at {off}, the file was {len_at_kill} long at the kill: {err}"
    );
    // It stored exactly one new incident and no duplicate.
    assert!(!err.contains("1 duplicate"), "{err}");
    d.ccsd.stop();
}

#[test]
fn an_attributable_leak_denies_its_lease_and_the_responder_reads_the_rotation_work() {
    let mut d = deploy(&[], None);
    d.wait_healthy();
    let session = match d.open_session() {
        Attempt::Bound(s) => s,
        other => panic!("{other:?}"),
    };
    // The detector learns the session's secret from the operator-provisioned
    // file named in the monitor's spec, read when a monitor starts. So the
    // monitor is killed and the restarted one reads it. Leases and sessions
    // share one ID space, so the session is the lease.
    let secret_file = d.conf.path().join("secret");
    private_file(&secret_file, SECRET);
    private_file(
        &d.conf.path().join("known.json"),
        &serde_json::json!([{"lease": hex(&session), "secret_file": secret_file}]).to_string(),
    );
    kill9(d.ccsd.monitor_pid(1));
    d.ccsd.monitor_pid(2);
    d.wait_healthy();
    assert!(d.report().is_empty());
    assert!(matches!(
        d.ccsd.ok(Message::SessionAuthorizeUse {
            session_id: session,
            incarnation_id: [101; 16],
            observed_at: now(),
        }),
        Message::SessionUses { .. }
    ));

    append(&d.log, &format!("debug dump: {SECRET}\n"));
    let rows = wait_for("the attributable incident", 30, || {
        let r = d.report();
        (!r.is_empty()).then_some(r)
    });
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].lease, Some(session));
    // Local denial and provider revocation are separate fields. No provider is
    // involved, so the provider's own status is unsupported, never "revoked".
    assert!(rows[0].local_denied);
    assert_eq!(rows[0].provider, PROVIDER_UNSUPPORTED);
    assert!(rows[0].fingerprint.is_some());

    // The session is denied for good.
    let reply = d.ccsd.call(Message::SessionAuthorizeUse {
        session_id: session,
        incarnation_id: [101; 16],
        observed_at: now(),
    });
    assert!(matches!(reply, Message::RuntimeRefused { .. }), "{reply:?}");
    // The rotation queue names the lease, and an attributable hit freezes nothing.
    match d.ccsd.ok(Message::RotationWorkRequest) {
        Message::RotationWork { items } => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].lease, session);
            assert_eq!(items[0].sources, vec![SOURCE.to_string()]);
            assert_eq!(items[0].incidents, 1);
            assert!(items[0].local_denied);
            assert_eq!(items[0].provider, PROVIDER_UNSUPPORTED);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        d.ccsd.ok(Message::FrozenSourcesRequest),
        Message::FrozenSources { sources } if sources.is_empty()
    ));
    // No byte of the credential is in the daemon's log or the store.
    let log = d.ccsd.stderr();
    assert!(
        !log.contains(SECRET) && !log.contains("do-not-leak"),
        "{log}"
    );
    for needle in [SECRET.as_bytes(), b"do-not-leak".as_slice()] {
        for (path, bytes) in files_under(d._store.path()) {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle),
                "{} holds a credential fragment",
                path.display()
            );
        }
    }
    d.ccsd.stop();
}

fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push((p, b));
            }
        }
    }
    out
}

#[test]
fn defeat_run_a_monitor_that_cannot_run_leaves_new_sessions_refused() {
    let mut d = deploy(&[], Some(Path::new("/bin/false")));
    // The monitor exits at once, again and again, and never reports healthy.
    d.ccsd.monitor_pid(1);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!d.ccsd.sources_healthy());
    match d.open_session() {
        Attempt::Refused(r) => assert!(r.contains("SourcePaused"), "{r}"),
        other => panic!("a session activated without a monitor: {other:?}"),
    }
    d.ccsd.stop();
}

#[test]
fn without_a_monitor_flag_no_source_is_registered_and_no_monitor_runs() {
    let sock = private_dir();
    let store = private_dir();
    let uid = me().to_string();
    let ccsd = Ccsd::start(
        &sock.path().join("core.sock"),
        &[
            "--allow-uid".into(),
            uid.clone(),
            "--test-software-seal".into(),
            "--store".into(),
            store.path().display().to_string(),
            "--create-store".into(),
            "--admin".into(),
            uid,
        ],
    );
    assert!(
        ccsd.sources_healthy(),
        "no mandatory source, so none unhealthy"
    );
    assert!(!ccsd.stderr().contains("monitor"), "{}", ccsd.stderr());
    // The monitor calls are refused to a UID that is not a monitor.
    let reply = ccsd.call(Message::MonitorCursorRequest {
        source: SOURCE.into(),
    });
    assert!(matches!(reply, Message::RuntimeRefused { .. }), "{reply:?}");
    ccsd.stop();
}
