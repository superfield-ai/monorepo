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
//! * `every_authority_operation_is_refused_after_the_deadline_and_resumes_with_the_sink`
//!   and `a_restart_ships_the_earlier_epoch_and_the_verifier_learns_the_new_key_from_core`
//!   (ADR 0032): renewal, secret release, key and typed signing are gated, and
//!   a core restart ships the earlier epoch while the verifier asks core for
//!   the key (no key file).
//!
//! * `a_running_core_rotates_the_audit_key_and_shipper_and_verifier_follow` (ADR
//!   0036): `AuditKeyRotate` on a running core with the real shipper, sink and
//!   verifier. No restart, no key file.
//!
//! Not proven: two UIDs, two hosts, a real object-lock store, a hardware
//! seal, load. The daemon's `--profile hardened` is still refused on Linux,
//! so "hardened" means receipts-only trust.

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
    /// The `ccsd` arguments after `--create-store`, for a restart.
    args: Vec<String>,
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
    let ver_sock = root.join("v.sock");
    let store = root.join("store");
    private(&store);
    let sock = root.join("c.sock");
    // The verifier learns every epoch's audit key from core's own socket and
    // checks the kernel's answer for who runs core (ADR 0032). No key file.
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
        "--core-socket",
        sock.to_str().unwrap(),
        "--core-uid",
        &me().to_string(),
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
            r#"{{"uid":{},"verifier_uid":{},"sink_socket":"{}","verifier_socket":"{}","poll_ms":100}}"#,
            me(),
            me(),
            sink_sock.display(),
            ver_sock.display()
        ),
    )
    .unwrap();
    let uid = me().to_string();
    let mut args: Vec<String> = vec![
        "--socket".into(),
        sock.display().to_string(),
        "--allow-uid".into(),
        uid.clone(),
        "--store".into(),
        store.display().to_string(),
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
    let log = Arc::new(Mutex::new(String::new()));
    let mut first = args.clone();
    first.push("--create-store".into());
    let ccsd = spawn_ccsd(&first, &log);
    Stack {
        root,
        sink_sock,
        sink,
        _verifier: verifier,
        ccsd,
        sock,
        journal: store.join("journal.log"),
        log,
        args,
    }
}

/// Starts `ccsd` and waits for it to listen. Its stderr goes to `log`.
fn spawn_ccsd(args: &[String], log: &Arc<Mutex<String>>) -> Child {
    let before = log.lock().unwrap().matches("listening on").count();
    let mut ccsd = Command::new(ccsd_bin())
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd");
    let mut reader = BufReader::new(ccsd.stderr.take().unwrap());
    let l2 = Arc::clone(log);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            l2.lock().unwrap().push_str(&line);
            line.clear();
        }
    });
    let end = Instant::now() + Duration::from_secs(30);
    while log.lock().unwrap().matches("listening on").count() <= before {
        assert!(
            Instant::now() < end,
            "ccsd did not start: {}",
            log.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    ccsd
}

impl Stack {
    /// Stops `ccsd` with SIGTERM (its exact PID, so the supervised shipper is
    /// stopped with it) and starts it again on the same store. A new stream
    /// epoch begins.
    fn restart_core(&mut self) {
        // SAFETY: SIGTERM to the exact pid of the child this test started.
        assert_eq!(
            unsafe { libc::kill(self.ccsd.id() as i32, libc::SIGTERM) },
            0
        );
        let _ = self.ccsd.wait();
        let _ = std::fs::remove_file(&self.sock);
        let id = self
            .log()
            .split("with store id ")
            .nth(1)
            .and_then(|r| r.split_whitespace().next().map(str::to_string))
            .expect("the store id in ccsd's log");
        let mut args = self.args.clone();
        args.extend(["--store-id".to_string(), id]);
        self.ccsd = spawn_ccsd(&args, &self.log);
    }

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

/// The refusal code of a `RuntimeRefused`, if that is what came back.
fn refused(m: &Message) -> Option<u16> {
    match m {
        Message::RuntimeRefused { code, .. } => Some(*code),
        _ => None,
    }
}

impl Stack {
    /// One call of every operation of the wire that grants authority or
    /// releases a secret and that a client of one UID can reach: renewal,
    /// secret release, password hash release, key signing and typed signing.
    /// (The grant, `prepare`, is `Stack::prepare`.) Provider mint, broker
    /// release and the App JWT need a configured broker and are proven in
    /// `receipt_ops_tests.rs`.
    fn authority_calls(&self) -> Vec<(&'static str, Option<u16>)> {
        let renew = self.call(Message::SessionRenew {
            session_id: [1; 16],
            incarnation_id: [2; 16],
            service_id: [1; 16],
            digest: [4; 32],
            observed_at: 1,
        });
        let release = self.call(Message::SecretRelease {
            path: "/app/x".into(),
        });
        let hash = self.call(Message::PasswordHashRelease {
            path: "/app/x".into(),
        });
        let sign = self.call(Message::KeySign {
            key_id: [9; 16],
            message: b"m".to_vec(),
        });
        let typed = self.call(Message::KeySignTyped {
            key_id: [9; 16],
            format: 1,
            nonce: 1,
            approved_digest: [0; 32],
            payload: vec![1],
        });
        vec![
            ("prepare", Some(self.prepare())),
            ("renew", refused(&renew)),
            ("secret release", refused(&release)),
            ("password hash release", refused(&hash)),
            ("key signing", refused(&sign)),
            ("typed signing", refused(&typed)),
        ]
    }

    /// The audit records of one stream epoch the journal holds.
    fn epoch_records(&self, epoch: u64) -> u64 {
        let mut n = 0;
        replay_readonly(&self.journal, |_, a| {
            if let Some(a) = a {
                if AuditRecord::decode(&a.bytes).unwrap().stream_epoch == epoch {
                    n += 1;
                }
            }
            Ok(())
        })
        .unwrap();
        n
    }
}

#[test]
fn every_authority_operation_is_refused_after_the_deadline_and_resumes_with_the_sink() {
    // The verifier runs. The sink does not.
    let mut s = stack("ship5", false, true, false);
    // Before the deadline no operation is refused with code 22.
    for (name, code) in s.authority_calls() {
        assert_ne!(code, Some(22), "{name} before the deadline");
    }
    wait_for("the denial", 90, || {
        (s.status().2 == HEALTH_DENY).then_some(())
    });
    // After it, every one is refused with the deadline code.
    for (name, code) in s.authority_calls() {
        assert_eq!(code, Some(22), "{name} after the deadline");
    }
    // The signing refusals are audited, outcome 100 + 22.
    let acts = s.actions();
    for a in [Action::KeySign, Action::TypedSign] {
        assert!(acts.contains(&(a as u8, 122)), "no audit record of {a:?}");
    }
    // The sink returns. The backlog ships, the verifier signs, core
    // acknowledges, and every operation is let through again.
    s.sink = Some(start_sink(&s.root, &s.sink_sock));
    s.caught_up();
    for (name, code) in s.authority_calls() {
        assert_ne!(code, Some(22), "{name} after a valid receipt");
    }
    assert!(!s.log().contains("panicked"));
}

#[test]
fn a_restart_ships_the_earlier_epoch_and_the_verifier_learns_the_new_key_from_core() {
    // The sink is down while epoch 1 makes its records, so none is retained
    // when core restarts.
    let mut s = stack("ship6", false, true, false);
    for _ in 0..3 {
        s.prepare();
    }
    let first = s.stream();
    s.restart_core();
    for _ in 0..2 {
        s.prepare();
    }
    s.sink = Some(start_sink(&s.root, &s.sink_sock));
    let (ack, head) = s.caught_up();
    let second = s.stream();
    assert_eq!(second.epoch, first.epoch + 1, "a restart is a new epoch");
    assert_eq!(s.status().3, TRUST_RECEIPTS);
    // The earlier epoch is in the sink in full, as the journal holds it.
    let n1 = s.epoch_records(first.epoch);
    assert!(n1 >= 3);
    let sink = RemoteSink::new(&s.sink_sock);
    wait_for("the earlier epoch to be retained", 30, || {
        (sink.sequences(first).unwrap() == (1..=n1).collect::<Vec<_>>()).then_some(())
    });
    assert_eq!(s.retained(), (1..=ack).collect::<Vec<_>>());
    assert!(head >= 2);
    // The receipt that let core acknowledge the new epoch came from a
    // verifier that was never handed a key file: it asked core.
    // An independent in-process verifier does the same and confirms the chain
    // across both epochs.
    let epochs = ccsd_audit::verifier_server::fetch_epochs(&s.sock, me()).unwrap();
    assert_eq!(epochs.len(), 2);
    let mut v = Verifier::new(
        Box::new(RemoteSink::new(&s.sink_sock)),
        [0; 65],
        [0; 32],
        ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap(),
    );
    v.set_epochs(epochs).unwrap();
    let last = sink.read(second, ack).unwrap();
    let hash: [u8; 32] = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&last).into()
    };
    assert!(
        v.request_receipt(second, ack, hash, 1).is_ok(),
        "the chain verifies across the epochs"
    );
    // Only the kernel's answer for the peer is believed: a wrong core UID is
    // refused before anything is asked.
    let wrong = ccsd_audit::verifier_server::fetch_epochs(&s.sock, me() + 1);
    assert!(wrong.unwrap_err().contains("not core's"));
    assert!(!s.log().contains("panicked"));
}

#[test]
fn a_running_core_rotates_the_audit_key_and_shipper_and_verifier_follow() {
    // The sink, the shipper and the verifier run from the start.
    let s = stack("ship7", false, true, true);
    let pid = s.ccsd.id();
    for _ in 0..3 {
        s.prepare();
    }
    let first = s.stream();
    let (ack1, _) = s.caught_up();
    assert!(ack1 >= 3);

    // Rotate while core runs. Records of the old epoch made just before it
    // may not be retained yet: the rotation must not lose them.
    s.prepare();
    let epochs = match s.call(Message::AuditKeyRotate) {
        Message::AuditEpochs { epochs } => epochs,
        other => panic!("rotate: {other:?}"),
    };
    assert_eq!(epochs.len(), 2, "no new epoch");
    assert_ne!(epochs[1].audit_key, epochs[0].audit_key);
    assert_eq!(s.ccsd.id(), pid, "core restarted");
    for _ in 0..2 {
        s.prepare();
    }
    let second = s.stream();
    assert_eq!(second.epoch, first.epoch + 1);

    // The shipper ships the old epoch in full and the new one, the verifier
    // takes the new key from core (no key file), and core acknowledges the new
    // epoch on a verified receipt.
    let (ack, head) = s.caught_up();
    assert!(ack == head && ack >= 3);
    assert_eq!(s.status().3, TRUST_RECEIPTS);
    let n1 = s.epoch_records(first.epoch);
    let sink = RemoteSink::new(&s.sink_sock);
    wait_for("the earlier epoch to be retained", 30, || {
        (sink.sequences(first).unwrap() == (1..=n1).collect::<Vec<_>>()).then_some(())
    });
    assert_eq!(s.retained(), (1..=ack).collect::<Vec<_>>());
    // The chain verifies across the change, in an independent verifier.
    let listed = ccsd_audit::verifier_server::fetch_epochs(&s.sock, me()).unwrap();
    assert_eq!(listed.len(), 2);
    let mut v = Verifier::new(
        Box::new(RemoteSink::new(&s.sink_sock)),
        [0; 65],
        [0; 32],
        ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap(),
    );
    v.set_epochs(listed).unwrap();
    let last = sink.read(second, ack).unwrap();
    let hash: [u8; 32] = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&last).into()
    };
    assert!(v.request_receipt(second, ack, hash, 1).is_ok());
    // The rotation is an audited record of the old epoch.
    assert!(s.actions().contains(&(Action::AuditKeyRotate as u8, 0)));
    assert!(!s.log().contains("panicked"));
}
