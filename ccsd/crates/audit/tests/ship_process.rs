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
//! seal. Load is in `load_process.rs`. The daemon's `--profile hardened` is
//! still refused on Linux, so "hardened" means receipts-only trust.

mod common;
#[path = "common/harness.rs"]
mod harness;

use std::time::{Duration, Instant};

use ccsd_audit::sink::{AuditSink, RemoteSink};
use ccsd_audit::verifier::Verifier;
use ccsd_core::audit::{Action, AuditRecord};
use ccsd_core::journal::replay_readonly;
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_protocol::audit_wire::{HEALTH_ALERT, HEALTH_DENY, HEALTH_OK, TRUST_RECEIPTS};
use ccsd_protocol::Message;
use harness::{me, stack, start_sink, start_sink_with, wait_for, Stack, KEY_ID, SEED};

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

/// Runs a batch of `n` records at `first` against a sink that stalls between
/// the write and the fsync, kills the sink there, and returns whether the
/// batch was acknowledged.
fn batch_killed_mid_write(
    root: &std::path::Path,
    chain: &common::Chain,
    first: u64,
    n: u64,
    extra: &[&str],
    sock: &std::path::Path,
) -> bool {
    let sink = start_sink_with(root, sock, extra);
    let objs: Vec<Vec<u8>> = (first..first + n).map(|s| chain.object(s)).collect();
    let stream = chain.stream;
    let client_sock = sock.to_path_buf();
    let t = std::thread::spawn(move || {
        RemoteSink::new(&client_sock)
            .append_batch(stream, first, &objs)
            .is_ok()
    });
    // The sink is inside its stall: the bytes are written, no fsync yet.
    std::thread::sleep(Duration::from_millis(600));
    // SAFETY: kill on the exact pid of the sink this test started.
    assert_eq!(unsafe { libc::kill(sink.pid(), libc::SIGKILL) }, 0);
    let acked = t.join().unwrap();
    drop(sink);
    acked
}

#[test]
fn a_sink_killed_between_write_and_fsync_never_acknowledges_a_record_that_is_not_durable() {
    let root = common::scratch("ship-killfsync");
    let sock = root.join("s.sock");
    let chain = common::Chain::new(1, 6);
    // Records 1 to 3 are acknowledged by a healthy sink.
    {
        let _sink = start_sink(&root, &sock);
        let objs: Vec<Vec<u8>> = (1..=3).map(|s| chain.object(s)).collect();
        RemoteSink::new(&sock)
            .append_batch(chain.stream, 1, &objs)
            .unwrap();
    }
    // Records 4 to 6 are written and the sink dies before they are durable.
    let acked = batch_killed_mid_write(&root, &chain, 4, 3, &["--test-stall-ms", "3000"], &sock);
    assert!(!acked, "a batch that was not durable was acknowledged");
    let _sink = start_sink(&root, &sock);
    let sink = RemoteSink::new(&sock);
    assert_eq!(
        sink.sequences(chain.stream).unwrap(),
        vec![1, 2, 3],
        "nothing unacknowledged is published, the stream is contiguous"
    );
    // The restart retries the whole batch and the stream stays contiguous.
    let objs: Vec<Vec<u8>> = (4..=6).map(|s| chain.object(s)).collect();
    sink.append_batch(chain.stream, 4, &objs).unwrap();
    assert_eq!(
        sink.sequences(chain.stream).unwrap(),
        (1..=6).collect::<Vec<_>>()
    );
    assert_eq!(sink.read(chain.stream, 5).unwrap(), chain.object(5));
}

/// The defeat run: a sink that answers before the batch is durable
/// (test-only `--test-ack-first`). The same kill finds an acknowledged record
/// that is not retained, so the test above would fail against it.
#[test]
fn defeat_a_sink_that_acknowledges_before_fsync_loses_an_acknowledged_record() {
    let root = common::scratch("ship-killfsync-defeat");
    let sock = root.join("s.sock");
    let chain = common::Chain::new(1, 3);
    let acked = batch_killed_mid_write(
        &root,
        &chain,
        1,
        3,
        &["--test-stall-ms", "3000", "--test-ack-first"],
        &sock,
    );
    assert!(acked, "the defeat sink answers first");
    let _sink = start_sink(&root, &sock);
    let missing = RemoteSink::new(&sock).sequences(chain.stream).unwrap();
    assert!(
        missing.is_empty(),
        "the defeat run finds acknowledged records that are not durable"
    );
}
