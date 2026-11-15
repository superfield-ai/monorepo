//! The audit shipper path with real processes (ADR 0024, feature
//! `ccsd-m5-audit-shipper-wire-and-daemon`).
//!
//! Tier: local two-process, one UID. The real `ccsd` starts and supervises the
//! real `ccsd-audit-shipper`. The real `ccsd-audit-sink` owns its 0700
//! directory. The real `ccsd-audit-verifier` (`--serve`) holds its own key in
//! its own 0700 directory. Each has its own socket. This test is only a client
//! of core's socket and a reader of the sink.
//!
//! * `a_record_reaches_retention_and_a_receipt_advances_core`: records are
//!   made in core, retained by the sink, confirmed by the verifier, and core's
//!   acknowledged sequence reaches its head on a verified receipt only.
//! * `a_killed_shipper_is_restarted_and_no_record_is_lost`: SIGKILL of the
//!   shipper by its exact PID, more records made while it is down, a restart
//!   by the daemon, and a contiguous retained stream.
//! * `a_lying_shipper_does_not_advance_acknowledgement_and_retains_nothing`:
//!   the shipper (test-only `--test-lie`) acknowledges without retention. The
//!   defeat run, with a core that believes the shipper's word, is in
//!   `crates/core/tests/audit_shipper_process.rs`.
//! * `a_daemon_with_a_dead_sink_refuses_a_grant_after_the_deadline`: no sink
//!   process, the 10 s alert and the 60 s denial are audited, a grant is
//!   refused with code 22, and starting the sink lifts it.
//!
//! Not proven: two UIDs, two hosts, a real object-lock store, a hardware
//! seal, restart of core (a new epoch is a new stream, and the verifier is
//! given the new audit key by file), load. The daemon's `--profile hardened`
//! is still refused on Linux, so "hardened" means receipts-only trust.

mod common;
use common::scratch;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_audit::sink::{hex, AuditSink, RemoteSink, StreamId};
use ccsd_audit::verifier::Verifier;
use ccsd_core::audit::{Action, AuditRecord};
use ccsd_core::journal::{replay_readonly, Event};
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_protocol::audit_wire::{HEALTH_ALERT, HEALTH_DENY, HEALTH_OK, TRUST_RECEIPTS};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const KEY_ID: [u8; 16] = [4; 16];
const SEED: [u8; 32] = [5; 32];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn private(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `target/<profile>/ccsd`, building it if this test run did not.
fn ccsd_bin() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    let dir = me.parent().unwrap().parent().unwrap();
    let p = dir.join("ccsd");
    if !p.is_file() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut b = Command::new(cargo);
        b.args(["build", "--offline", "-p", "ccsd-core", "--bin", "ccsd"]);
        if dir.file_name().is_some_and(|n| n == "release") {
            b.arg("--release");
        }
        assert!(b.status().unwrap().success(), "cannot build ccsd");
    }
    assert!(p.is_file(), "no ccsd at {}", p.display());
    p
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_ready(mut cmd: Command) -> Proc {
    let mut child = cmd.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    Proc(child)
}

struct Stack {
    root: PathBuf,
    sink_sock: PathBuf,
    sink: Option<Proc>,
    _verifier: Proc,
    ccsd: Child,
    sock: PathBuf,
    journal: PathBuf,
    log: Arc<Mutex<String>>,
    key_file: PathBuf,
}

impl Drop for Stack {
    fn drop(&mut self) {
        let _ = self.ccsd.kill();
        let _ = self.ccsd.wait();
    }
}

fn start_sink(root: &Path, sock: &Path) -> Proc {
    let dir = root.join("sink");
    private(&dir);
    let mut c = Command::new(env!("CARGO_BIN_EXE_ccsd-audit-sink"));
    c.args([
        "--dir",
        dir.to_str().unwrap(),
        "--socket",
        sock.to_str().unwrap(),
    ]);
    spawn_ready(c)
}

/// `lie`: run the shipper with `--test-lie`. `trusted_issuer`: pin the
/// verifier's key (receipts-only trust). `sink`: start the sink process.
fn stack(name: &str, lie: bool, trusted_issuer: bool, sink: bool) -> Stack {
    let root = scratch(name);
    let sink_sock = root.join("s.sock");
    let sink = sink.then(|| start_sink(&root, &sink_sock));
    let ver_dir = root.join("ver");
    private(&ver_dir);
    let seed_file = ver_dir.join("seed");
    std::fs::write(&seed_file, hex(&SEED)).unwrap();
    std::fs::set_permissions(&seed_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let key_file = ver_dir.join("audit-key");
    let ver_sock = root.join("v.sock");
    let mut v = Command::new(env!("CARGO_BIN_EXE_ccsd-audit-verifier"));
    v.args([
        "--serve",
        ver_sock.to_str().unwrap(),
        "--sink",
        sink_sock.to_str().unwrap(),
        "--seed-file",
        seed_file.to_str().unwrap(),
        "--key-id",
        &hex(&KEY_ID),
        "--audit-key-file",
        key_file.to_str().unwrap(),
    ]);
    let verifier = spawn_ready(v);

    let shipper = env!("CARGO_BIN_EXE_ccsd-audit-shipper");
    let prog = root.join("ship.sh");
    let extra = if lie { " --test-lie" } else { "" };
    std::fs::write(&prog, format!("#!/bin/sh\nexec {shipper} \"$@\"{extra}\n")).unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = root.join("ship.json");
    std::fs::write(
        &spec,
        format!(
            r#"{{"uid":{},"sink_socket":"{}","verifier_socket":"{}","poll_ms":100}}"#,
            me(),
            sink_sock.display(),
            ver_sock.display()
        ),
    )
    .unwrap();
    let store = root.join("store");
    private(&store);
    let sock = root.join("c.sock");
    let uid = me().to_string();
    let mut args: Vec<String> = vec![
        "--socket".into(),
        sock.display().to_string(),
        "--allow-uid".into(),
        uid.clone(),
        "--store".into(),
        store.display().to_string(),
        "--create-store".into(),
        "--admin".into(),
        uid,
        "--audit-shipper".into(),
        spec.display().to_string(),
        "--audit-shipper-bin".into(),
        prog.display().to_string(),
    ];
    if trusted_issuer {
        let issuer = ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap();
        args.push("--receipt-issuer-key".into());
        args.push(format!("{}:{}", hex(&KEY_ID), hex(&issuer.public_key())));
    }
    let mut ccsd = Command::new(ccsd_bin())
        .args(&args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd");
    let log = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut reader = BufReader::new(ccsd.stderr.take().unwrap());
    let l2 = Arc::clone(&log);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            l2.lock().unwrap().push_str(&line);
            if line.contains("listening on") {
                let _ = tx.send(());
            }
            line.clear();
        }
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(30)).is_ok(),
        "ccsd did not start: {}",
        log.lock().unwrap()
    );
    let s = Stack {
        root,
        sink_sock,
        sink,
        _verifier: verifier,
        ccsd,
        sock,
        journal: store.join("journal.log"),
        log,
        key_file,
    };
    // The verifier pins the audit key of core's current epoch, read from the
    // journal's start record.
    std::fs::write(&s.key_file, hex(&s.audit_key())).unwrap();
    s
}

impl Stack {
    fn audit_key(&self) -> [u8; 65] {
        let mut key = None;
        replay_readonly(&self.journal, |e, _| {
            if let Event::Started { audit_key, .. } = e {
                key = Some(*audit_key);
            }
            Ok(())
        })
        .unwrap();
        key.expect("a start record")
    }

    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [1; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    /// One session prepare, with no policy applied: refused `NoPolicy` (3), or
    /// `AuditDeadline` (22) once the deadline passed. Either way core makes
    /// one audit record. Returns the refusal code.
    fn prepare(&self) -> u16 {
        match self.call(Message::SessionPrepare {
            service_id: [1; 16],
            incarnation_id: [2; 16],
            nonce: [3; 16],
            digest: [4; 32],
            job_deadline: None,
            path: "/app/db".into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec!["connect".into()],
            destination: None,
            delivery_mode: 0,
        }) {
            Message::RuntimeRefused { code, .. } => code,
            other => panic!("prepare: {other:?}"),
        }
    }

    /// (acknowledged, head, health, trust)
    fn status(&self) -> (u64, u64, u8, u8) {
        match self.call(Message::AuditStatusRequest) {
            Message::AuditStatus { status } => (
                status.acknowledged,
                status.head,
                status.health,
                status.trust,
            ),
            other => panic!("status: {other:?}"),
        }
    }

    fn stream(&self) -> StreamId {
        match self.call(Message::AuditPull { after: 0, max: 1 }) {
            Message::AuditBatch { batch } => StreamId {
                store_id: batch.store_id,
                incarnation: batch.incarnation,
                epoch: batch.epoch,
            },
            other => panic!("pull: {other:?}"),
        }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// The pid of shipper start number `n`, from ccsd's own log.
    fn shipper_pid(&self, n: u64) -> i32 {
        let want = format!("(start {n})");
        wait_for(&format!("shipper start {n}"), 30, || {
            self.log()
                .lines()
                .find(|l| l.contains("audit shipper: started pid") && l.contains(&want))
                .and_then(|l| l.split("started pid ").nth(1))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|p| p.parse().ok())
        })
    }

    fn actions(&self) -> Vec<(u8, u16)> {
        let mut v = Vec::new();
        replay_readonly(&self.journal, |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                v.push((r.action, r.outcome));
            }
            Ok(())
        })
        .unwrap();
        v
    }

    /// Waits until core's acknowledged sequence has reached its head, and the
    /// head has stopped moving.
    fn caught_up(&self) -> (u64, u64) {
        wait_for("acknowledged == head", 40, || {
            let (a, h, ..) = self.status();
            (h > 0 && a == h).then_some((a, h))
        })
    }

    /// The retained sequences, read from the sink process.
    fn retained(&self) -> Vec<u64> {
        RemoteSink::new(&self.sink_sock)
            .sequences(self.stream())
            .unwrap()
    }
}

#[test]
fn a_record_reaches_retention_and_a_receipt_advances_core() {
    let s = stack("ship1", false, true, true);
    for _ in 0..3 {
        assert_eq!(s.prepare(), 3);
    }
    let (ack, head) = s.caught_up();
    assert!(head >= 3);
    assert_eq!(s.status().3, TRUST_RECEIPTS, "only receipts advance it");
    assert_eq!(s.retained(), (1..=ack).collect::<Vec<_>>());
    // An independent verifier, in this process, reads the sink back and
    // confirms the chain to the same head.
    let stream = s.stream();
    let sink = RemoteSink::new(&s.sink_sock);
    let last = sink.read(stream, ack).unwrap();
    let hash: [u8; 32] = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&last).into()
    };
    let mut v = Verifier::new(
        Box::new(RemoteSink::new(&s.sink_sock)),
        s.audit_key(),
        [0; 32],
        ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap(),
    );
    assert!(v.request_receipt(stream, ack, hash, 1).is_ok());
    // The advance was a verified receipt, audited at most once a minute.
    assert!(s
        .actions()
        .iter()
        .any(|(a, _)| *a == Action::ReceiptAdvanced as u8));
    assert!(!s.log().contains("panicked"));
}

#[test]
fn a_killed_shipper_is_restarted_and_no_record_is_lost() {
    let s = stack("ship2", false, true, true);
    for _ in 0..2 {
        s.prepare();
    }
    s.caught_up();
    let pid = s.shipper_pid(1);
    // SAFETY: kill on the exact pid of the shipper, the daemon's child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    // Records made while the shipper is down.
    for _ in 0..4 {
        s.prepare();
    }
    let second = s.shipper_pid(2);
    assert_ne!(pid, second, "the daemon started a new shipper");
    let (ack, head) = s.caught_up();
    assert!(head >= 6);
    assert_eq!(
        s.retained(),
        (1..=ack).collect::<Vec<_>>(),
        "contiguous, none missing"
    );
    assert!(s.status().3 == TRUST_RECEIPTS);
}

#[test]
fn a_lying_shipper_does_not_advance_acknowledgement_and_retains_nothing() {
    let s = stack("ship3", true, true, true);
    for _ in 0..3 {
        s.prepare();
    }
    // The shipper acknowledges the head on every pass. Core refuses and audits.
    wait_for("a refusal to be audited", 20, || {
        s.actions()
            .iter()
            .any(|(a, _)| *a == Action::ReceiptRejected as u8)
            .then_some(())
    });
    std::thread::sleep(Duration::from_secs(1));
    let (ack, head, ..) = s.status();
    assert_eq!(ack, 0, "the lie did not advance it");
    assert!(head >= 3);
    assert!(
        s.retained().is_empty(),
        "the lying shipper retained nothing"
    );
}

#[test]
fn a_daemon_with_a_dead_sink_refuses_a_grant_after_the_deadline() {
    // The verifier runs. The sink does not: its socket does not exist.
    let mut s = stack("ship4", false, true, false);
    let started = Instant::now();
    assert_eq!(s.prepare(), 3);
    assert_eq!(s.status().2, HEALTH_OK);
    // The 10 s alert.
    wait_for("the alert", 30, || {
        (s.status().2 == HEALTH_ALERT).then_some(())
    });
    assert!(started.elapsed() >= Duration::from_secs(9));
    assert_eq!(s.prepare(), 3, "still granted before the deadline");
    // The 60 s denial.
    wait_for("the denial", 70, || {
        (s.status().2 == HEALTH_DENY).then_some(())
    });
    assert!(started.elapsed() >= Duration::from_secs(59));
    assert_eq!(s.prepare(), 22, "a new grant is refused after the deadline");
    // Both transitions were audited, once each (the tick runs every second).
    let watch = |s: &Stack| -> Vec<u16> {
        s.actions()
            .into_iter()
            .filter(|(a, _)| *a == Action::ReceiptAlert as u8)
            .map(|(_, o)| o)
            .collect()
    };
    wait_for("the denial to be audited", 10, || {
        (watch(&s).len() == 2).then_some(())
    });
    assert_eq!(watch(&s), [0, 122], "alert, then denial (100 + code 22)");
    // The sink comes up. The shipper retains the backlog, the verifier signs,
    // core acknowledges, and the denial lifts.
    s.sink = Some(start_sink(&s.root, &s.sink_sock));
    s.caught_up();
    assert_eq!(s.prepare(), 3, "granting resumes after a valid receipt");
}
