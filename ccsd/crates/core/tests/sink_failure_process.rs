//! The sink path against a transport that lies, replays or fails (ADR 0011
//! Validation, feature `ccsd-m5-sink-failure-tests`).
//!
//! Tier: local two-process, ONE UID. The real `ccsd` binary runs in its own
//! 0700 store and config directories. This test is the fault proxy: it stands
//! where the verifier's receipts reach core, holds the verifier's pinned key
//! where a case needs a validly signed receipt, and corrupts what it sends.
//! The daemon starts `sleep` in the shipper's place, so only this test can
//! advance the acknowledged sequence. One UID is what this host offers: a
//! second user cannot be used without root, so nothing here shows that a
//! second UID is refused. The real shipper, sink and verifier processes are in
//! `crates/audit/tests/ship_process.rs`, and the verifier's own refusal to
//! sign for a record the sink never retained is in
//! `crates/audit/tests/verifier.rs` and `epochs.rs`. They are cited, not
//! repeated. Already proven in `audit_shipper_process.rs`: a shipper's own
//! acknowledgement, a forged signature, an unpinned key and a wrong hash.
//!
//! Cases added here:
//! * `every_bad_receipt_leaves_acknowledgement_unchanged_and_each_is_audited`:
//!   replayed stale receipt, another shard's receipt, an older incarnation, an
//!   older stream epoch (after a core restart), a receipt for a record core
//!   never wrote, a receipt for a record nobody retained (wrong hash), and a
//!   retention time outside the skew. Each is refused by name.
//! * `lies_then_silence_past_the_deadline_denies_grants_and_a_valid_receipt_lifts_it`:
//!   after the lies the 60 s deadline passes, a grant is refused with code 22,
//!   a further lie does not lift it, a valid receipt does.
//! * `sink_or_verifier_silent_for_over_60_s_denies_new_grants_and_a_receipt_lifts_it`:
//!   a sink that is down or full, or a verifier that is down, all look the same
//!   to core: no receipt arrives. The process-level dead-sink case is in
//!   `ship_process.rs`.
//! * `a_compromised_verifier_key_acknowledges_records_nobody_retained`: the
//!   independent-verifier compromise consequence, stated by a test.
//! * `defeat_run_without_the_hash_match_a_non_retained_receipt_advances`: the
//!   defeat run with the test-only `--test-defeat-receipt-hash-match` flag.
//!
//! Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal,
//! a real sink-full condition (modelled as no receipt), load.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action, AuditRecord, SignedAudit};
use ccsd_core::journal::replay_readonly;
use ccsd_core::receipt::{Receipt, ReceiptIssuer};
use ccsd_protocol::audit_wire::{AuditBatchWire, HEALTH_DENY, HEALTH_OK};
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
    args: Vec<String>,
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
    let child = spawn_ccsd(&args);
    Ccsd {
        child,
        socket: sock,
        journal: store.path().join("journal.log"),
        args,
        _store: store,
        _conf: conf,
    }
}

fn spawn_ccsd(args: &[String]) -> Child {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(args)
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
    child
}

impl Ccsd {
    /// Stops core by its exact child and starts it again on the same store: a
    /// new stream epoch of the same incarnation.
    fn restart(&mut self, store_id: [u8; 16]) {
        // SAFETY: SIGTERM to the exact pid of the child this test started: a
        // clean stop, so the store reopens without reconciliation.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) },
            0
        );
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        let mut args: Vec<String> = self
            .args
            .iter()
            .filter(|a| *a != "--create-store")
            .cloned()
            .collect();
        args.extend(["--store-id".into(), hex(&store_id)]);
        self.child = spawn_ccsd(&args);
    }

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
    // A pull returns only the unacknowledged records, so find it by sequence.
    // A sequence core never wrote gets a made-up hash.
    b.records
        .iter()
        .find(|r| AuditRecord::decode(&r.bytes).unwrap().sequence == seq)
        .map(|r| {
            SignedAudit {
                bytes: r.bytes.clone(),
                signature: r.signature,
            }
            .hash()
        })
        .unwrap_or([0x99; 32])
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

/// A receipt the pinned verifier key signs, with one field the fault proxy
/// changes. The default retention time is honest.
fn signed(b: &AuditBatchWire, seq: u64, tamper: impl FnOnce(&mut Receipt)) -> Message {
    let issuer = ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut r = Receipt {
        store_id: b.store_id,
        store_incarnation: b.incarnation,
        stream_epoch: b.epoch,
        sequence: seq,
        record_hash: hash_of(b, seq),
        retained_at: now,
        receipt_key_id: KEY_ID,
    };
    tamper(&mut r);
    let s = issuer.sign(r);
    Message::ReceiptSubmit {
        receipt: s.bytes,
        signature: s.signature,
    }
}

impl Ccsd {
    fn health(&self) -> u8 {
        match self.call(Message::AuditStatusRequest) {
            Message::AuditStatus { status } => status.health,
            other => panic!("status: {other:?}"),
        }
    }

    /// A grant attempt: refused with 3 (no policy) while core serves, with 22
    /// once the audit deadline has passed.
    fn grant_code(&self) -> u16 {
        let m = self.call(Message::SessionPrepare {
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
        match m {
            Message::RuntimeRefused { code, .. } => code,
            other => panic!("grant: {other:?}"),
        }
    }

    fn rejected_count(&self) -> usize {
        self.audit_actions()
            .iter()
            .filter(|(a, _)| *a == Action::ReceiptRejected as u8)
            .count()
    }
}

#[test]
fn every_bad_receipt_leaves_acknowledgement_unchanged_and_each_is_audited() {
    let mut c = start(true, &[]);
    for _ in 0..4 {
        c.make_record();
    }
    let b = c.pull();
    assert!(b.head >= 4);
    let mid = b.head - 1;
    // Replay: a valid receipt for `mid` is accepted once, then more records
    // are made and the same bytes are sent again. It never lowers or moves it.
    let good = signed(&b, mid, |_| {});
    assert_eq!(c.call(good.clone()), Message::ControlOk);
    assert_eq!(c.status().0, mid);
    c.make_record();
    let b2 = c.pull();
    let mut rejected = c.rejected_count();
    let mut lie = |c: &Ccsd, name: &str, m: Message, reason: &str| {
        let before = c.status().0;
        let (code, why) = c.refused(m);
        assert_eq!(code, 23, "{name}: {why}");
        assert!(why.contains(reason), "{name}: wanted {reason}, got {why}");
        assert_eq!(c.status().0, before, "{name} moved the acknowledgement");
        rejected += 1;
        assert_eq!(c.rejected_count(), rejected, "{name} was not audited");
    };
    lie(&c, "replayed", good, "NotAboveCurrent");
    let top = b2.head;
    lie(
        &c,
        "another shard",
        signed(&b2, top, |r| r.store_id = [0x77; 16]),
        "WrongStore",
    );
    lie(
        &c,
        "an older incarnation",
        signed(&b2, top, |r| r.store_incarnation = b2.incarnation + 1),
        "WrongIncarnation",
    );
    lie(
        &c,
        "a record core never wrote",
        signed(&b2, top, |r| r.sequence = top + 50),
        "UnknownSequence",
    );
    lie(
        &c,
        "a record nobody retained (wrong hash)",
        signed(&b2, top, |r| r.record_hash = [0xab; 32]),
        "HashMismatch",
    );
    lie(
        &c,
        "retained long ago",
        signed(&b2, top, |r| r.retained_at = 1_000),
        "RetainedOutsideSkew",
    );
    lie(
        &c,
        "retained in the future",
        signed(&b2, top, |r| r.retained_at += 3_600),
        "RetainedOutsideSkew",
    );
    assert_eq!(c.status().0, mid, "only the one valid receipt advanced it");
    // An older stream epoch: core restarts (a new epoch, the same store), and
    // a receipt of the earlier epoch, validly signed, is refused.
    c.restart(b2.store_id);
    c.make_record();
    let fresh = c.pull();
    assert!(fresh.epoch > b2.epoch, "a restart is a new stream epoch");
    let before = c.status().0;
    let (code, why) = c.refused(signed(&b2, top, |_| {}));
    assert_eq!(code, 23);
    assert!(why.contains("WrongEpoch"), "{why}");
    assert_eq!(c.status().0, before, "an old-epoch receipt moved it");
    assert!(before < fresh.head);
}

#[test]
fn lies_then_silence_past_the_deadline_denies_grants_and_a_valid_receipt_lifts_it() {
    let c = start(true, &[]);
    c.make_record();
    let b = c.pull();
    assert_eq!(c.grant_code(), 3, "served before the deadline");
    assert_eq!(c.health(), HEALTH_OK);
    // Lies, one of each kind, early on. None counts as a receipt.
    let bad = [
        signed(&b, b.head, |r| r.store_id = [0x77; 16]),
        signed(&b, b.head, |r| r.record_hash = [1; 32]),
        signed(&b, b.head, |r| r.store_incarnation += 1),
        signed(&b, b.head, |r| r.stream_epoch += 1),
    ];
    for m in bad.clone() {
        assert_eq!(c.refused(m).0, 23);
    }
    assert_eq!(c.status().0, 0);
    wait_for("the denial", 75, || {
        (c.health() == HEALTH_DENY).then_some(())
    });
    assert_eq!(c.grant_code(), 22, "a grant is refused past the deadline");
    // A lie while denied does not lift it.
    for m in bad {
        assert_eq!(c.refused(m).0, 23);
    }
    assert_eq!(c.status().0, 0);
    assert_eq!(c.grant_code(), 22, "lies do not lift the denial");
    // A valid receipt does.
    let b = c.pull();
    assert_eq!(c.call(signed(&b, b.head, |_| {})), Message::ControlOk);
    assert_eq!(c.status().0, b.head);
    assert_eq!(c.grant_code(), 3, "granting resumes after a valid receipt");
}

#[test]
fn sink_or_verifier_silent_for_over_60_s_denies_new_grants_and_a_receipt_lifts_it() {
    // A sink that is down or full, or a verifier that is down, cannot make a
    // receipt: from core's side nothing arrives. This test sends nothing.
    let c = start(true, &[]);
    c.make_record();
    let started = Instant::now();
    assert_eq!(c.grant_code(), 3);
    wait_for("the denial", 75, || {
        (c.health() == HEALTH_DENY).then_some(())
    });
    assert!(started.elapsed() >= Duration::from_secs(55));
    assert_eq!(c.grant_code(), 22);
    assert_eq!(c.status().0, 0, "nothing was acknowledged");
    let b = c.pull();
    assert_eq!(c.call(signed(&b, b.head, |_| {})), Message::ControlOk);
    assert_eq!(c.grant_code(), 3);
}

/// The consequence of a compromised independent verifier. Core pins the
/// verifier's public key and checks every field of a receipt against its own
/// records, so the holder of that key cannot name another shard, an older
/// incarnation or epoch, a record core did not write, or a wrong hash (the
/// first test). It CAN sign the true hash of a record that nobody retained,
/// and core cannot tell: acknowledgement advances and the deadline never
/// fires. Retention then rests on the verifier's key alone. The defence is the
/// verifier's own 0700 directory and key, and a second verifier or a
/// checkpoint comparison, which are not built here.
#[test]
fn a_compromised_verifier_key_acknowledges_records_nobody_retained() {
    let c = start(true, &[]);
    for _ in 0..3 {
        c.make_record();
    }
    let b = c.pull();
    // No sink exists in this test: nothing was retained anywhere.
    assert_eq!(c.call(signed(&b, b.head, |_| {})), Message::ControlOk);
    assert_eq!(
        c.status().0,
        b.head,
        "believed, though nothing was retained"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(c.health(), HEALTH_OK);
}

#[cfg(feature = "test-defeat-receipt-trust")]
#[test]
fn defeat_run_without_the_hash_match_a_non_retained_receipt_advances() {
    // The first test refuses a receipt for a non-retained hash. With the
    // test-only switch the hash is not compared and it advances.
    let c = start(true, &["--test-defeat-receipt-hash-match"]);
    c.make_record();
    let b = c.pull();
    let bogus = signed(&b, b.head, |r| r.record_hash = [0xab; 32]);
    assert_eq!(c.call(bogus), Message::ControlOk);
    assert_eq!(
        c.status().0,
        b.head,
        "the non-retained receipt wrongly advanced"
    );
}
