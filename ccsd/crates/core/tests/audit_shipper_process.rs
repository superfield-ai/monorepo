//! Core's audit shipping wire against the real `ccsd` binary (ADR 0024,
//! feature `ccsd-m5-audit-shipper-wire-and-daemon`).
//!
//! The test plays the shipper: it is the one UID the daemon names with
//! `--audit-shipper`, and it speaks only core's socket. The daemon starts a
//! stand-in program in the shipper's place (`sleep`), so the only thing that
//! can advance the acknowledged sequence is what this test sends. The real
//! shipper, sink and verifier processes are in
//! `crates/audit/tests/ship_process.rs`.
//!
//! * `a_lying_shipper_does_not_advance_acknowledgement_with_a_pinned_issuer`:
//!   the shipper's own acknowledgement, a forged receipt, a receipt from an
//!   unpinned key and a receipt for another record's hash all leave the
//!   sequence at 0 and are refused by name. A receipt the pinned issuer signs
//!   for core's own record advances it.
//! * `defeat_run_with_the_test_switch_the_lying_shipper_advances`: the same
//!   lie with the test-only `--test-defeat-receipt-trust` flag is believed. The
//!   test above is the one this breaks.
//! * `without_an_issuer_key_the_development_trust_is_declared_and_believes_the_shipper`:
//!   the limit of the development profile, stated by a test.
//!
//! One UID runs everything here. The daemon's own `--profile hardened` is
//! still refused on Linux (no operator seal backend), so "hardened" here means
//! receipts-only trust, which is what the hardened profile requires.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action, AuditRecord, SignedAudit};
use ccsd_core::journal::replay_readonly;
use ccsd_core::receipt::{Receipt, ReceiptIssuer};
use ccsd_protocol::audit_wire::{AuditBatchWire, TRUST_DEVELOPMENT_SHIPPER_ACK, TRUST_RECEIPTS};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const KEY_ID: [u8; 16] = [4; 16];
const SEED: [u8; 32] = [5; 32];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
    journal: PathBuf,
    _store: tempfile::TempDir,
    _conf: tempfile::TempDir,
}

fn start(trusted_issuer: bool, extra: &[&str]) -> Ccsd {
    let store = private_dir();
    let conf = private_dir();
    let sock = conf.path().join("c.sock");
    // The stand-in for the shipper program: it does nothing.
    let prog = conf.path().join("shipper.sh");
    std::fs::write(&prog, "#!/bin/sh\nexec sleep 3600\n").unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = conf.path().join("shipper.json");
    std::fs::write(
        &spec,
        serde_json::json!({
            "uid": me(),
            "sink_socket": conf.path().join("sink.sock"),
            "poll_ms": 100,
        })
        .to_string(),
    )
    .unwrap();
    let uid = me().to_string();
    let mut args: Vec<String> = vec![
        "--socket".into(),
        sock.display().to_string(),
        "--allow-uid".into(),
        uid.clone(),
        "--test-software-seal".into(),
        "--store".into(),
        store.path().display().to_string(),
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
    args.extend(extra.iter().map(|s| s.to_string()));
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(&args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd");
    let log = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut reader = BufReader::new(child.stderr.take().unwrap());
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
    if rx.recv_timeout(Duration::from_secs(300)).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("ccsd did not start: {}", log.lock().unwrap());
    }
    Ccsd {
        child,
        socket: sock,
        journal: store.path().join("journal.log"),
        _store: store,
        _conf: conf,
    }
}

impl Ccsd {
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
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

    /// One refused session prepare: it makes one audit record.
    fn make_record(&self) {
        let r = self.call(Message::SessionPrepare {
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
        });
        assert!(
            matches!(r, Message::RuntimeRefused { code: 3, .. }),
            "{r:?}"
        );
    }

    fn pull(&self) -> AuditBatchWire {
        match self.call(Message::AuditPull { after: 0, max: 256 }) {
            Message::AuditBatch { batch } => batch,
            other => panic!("pull: {other:?}"),
        }
    }

    /// (acknowledged, head, trust)
    fn status(&self) -> (u64, u64, u8) {
        match self.call(Message::AuditStatusRequest) {
            Message::AuditStatus { status } => (status.acknowledged, status.head, status.trust),
            other => panic!("status: {other:?}"),
        }
    }

    /// The refusal code and reason of a call that must be refused.
    fn refused(&self, m: Message) -> (u16, String) {
        match self.call(m) {
            Message::RuntimeRefused { code, reason } => (code, reason),
            other => panic!("not refused: {other:?}"),
        }
    }

    fn audit_actions(&self) -> Vec<(u8, u16)> {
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
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hash_of(b: &AuditBatchWire, seq: u64) -> [u8; 32] {
    let r = &b.records[(seq - 1) as usize];
    SignedAudit {
        bytes: r.bytes.clone(),
        signature: r.signature,
    }
    .hash()
}

fn receipt(b: &AuditBatchWire, seq: u64, hash: [u8; 32], seed: u8, key: [u8; 16]) -> Message {
    let issuer = ReceiptIssuer::from_seed(&[seed; 32], key).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let s = issuer.sign(Receipt {
        store_id: b.store_id,
        store_incarnation: b.incarnation,
        stream_epoch: b.epoch,
        sequence: seq,
        record_hash: hash,
        retained_at: now,
        receipt_key_id: key,
    });
    Message::ReceiptSubmit {
        receipt: s.bytes,
        signature: s.signature,
    }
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

#[test]
fn a_lying_shipper_does_not_advance_acknowledgement_with_a_pinned_issuer() {
    let c = start(true, &[]);
    for _ in 0..3 {
        c.make_record();
    }
    let b = c.pull();
    assert_eq!(b.records.len() as u64, b.head);
    assert!(b.head >= 3);
    assert_eq!(c.status().2, TRUST_RECEIPTS);
    // The lie: the shipper says it retained everything.
    let (code, why) = c.refused(Message::ShipperAck { sequence: b.head });
    assert_eq!(code, 23);
    assert!(why.contains("ShipperAckNotTrusted"), "{why}");
    // A forged signature, an unpinned key and another record's hash.
    let mut forged = receipt(&b, b.head, hash_of(&b, b.head), 5, KEY_ID);
    if let Message::ReceiptSubmit { signature, .. } = &mut forged {
        *signature = [0; 64];
    }
    assert!(c.refused(forged).1.contains("BadSignature"));
    let stranger = receipt(&b, b.head, hash_of(&b, b.head), 9, [8; 16]);
    assert!(c.refused(stranger).1.contains("UnpinnedKey"));
    let wrong = receipt(&b, b.head, [0xee; 32], 5, KEY_ID);
    assert!(c.refused(wrong).1.contains("HashMismatch"));
    assert_eq!(c.status().0, 0, "nothing advanced");
    // The pinned issuer's receipt for core's own record advances it.
    let ok = receipt(&b, b.head, hash_of(&b, b.head), 5, KEY_ID);
    assert_eq!(c.call(ok), Message::ControlOk);
    assert_eq!(c.status().0, b.head);
    // Every refusal was audited.
    let rejected = c
        .audit_actions()
        .iter()
        .filter(|(a, _)| *a == Action::ReceiptRejected as u8)
        .count();
    assert_eq!(rejected, 4);
}

#[cfg(feature = "test-defeat-receipt-trust")]
#[test]
fn defeat_run_with_the_test_switch_the_lying_shipper_advances() {
    let c = start(true, &["--test-defeat-receipt-trust"]);
    c.make_record();
    let b = c.pull();
    // With the switch the shipper's word alone is believed, so the assertion
    // of the test above, that nothing advanced, would fail.
    assert_eq!(
        c.call(Message::ShipperAck { sequence: b.head }),
        Message::ControlOk
    );
    assert_eq!(c.status().0, b.head);
    let mut forged = receipt(&b, b.head + 1, [0; 32], 9, [8; 16]);
    if let Message::ReceiptSubmit { signature, .. } = &mut forged {
        *signature = [0; 64];
    }
    let _ = c.call(forged);
}

#[test]
fn without_an_issuer_key_the_development_trust_is_declared_and_believes_the_shipper() {
    let c = start(false, &[]);
    c.make_record();
    let b = c.pull();
    let (_, _, trust) = c.status();
    assert_eq!(trust, TRUST_DEVELOPMENT_SHIPPER_ACK);
    // The first audit record declares the trust.
    assert_eq!(c.audit_actions()[0].0, Action::ReceiptTrust as u8);
    assert_eq!(
        c.call(Message::ShipperAck { sequence: b.head }),
        Message::ControlOk
    );
    wait_for("the acknowledgement", 5, || {
        (c.status().0 == b.head).then_some(())
    });
}

#[test]
fn only_the_shipper_uid_may_use_the_audit_messages() {
    // This UID is the shipper, so the refusal is shown with a daemon that
    // names no shipper: every audit message is refused to everyone.
    let store = private_dir();
    let conf = private_dir();
    let sock = conf.path().join("c.sock");
    let uid = me().to_string();
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(["--socket", sock.to_str().unwrap(), "--allow-uid", &uid])
        .args([
            "--test-software-seal",
            "--store",
            store.path().to_str().unwrap(),
            "--create-store",
        ])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the socket", 30, || Path::new(&sock).exists().then_some(()));
    std::thread::sleep(Duration::from_millis(200));
    let mut s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    for m in [
        Message::AuditPull { after: 0, max: 8 },
        Message::ShipperAck { sequence: 1 },
        Message::AuditStatusRequest,
    ] {
        write_frame(
            &mut s,
            &Frame {
                request_id: [2; 16],
                message: m,
            },
        )
        .unwrap();
        let r = read_frame(&mut s).unwrap().message;
        assert!(
            matches!(r, Message::RuntimeRefused { code: 1, .. }),
            "{r:?}"
        );
    }
    let _ = child.kill();
    let _ = child.wait();
}
