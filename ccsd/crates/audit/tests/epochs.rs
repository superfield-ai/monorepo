//! The verifier across stream epochs (ADR 0032, feature
//! `ccsd-m5-audit-deadline-gates-complete-and-restart-shipping`).
//!
//! Core's restart opens epoch 2 under a new audit key, and its genesis binds
//! the head of epoch 1. The verifier takes each epoch's key and genesis binding
//! from core (`set_epochs`), and signs a receipt for the current epoch only if
//! every earlier epoch is retained in full and chains.

mod common;
use common::*;

use ccsd_audit::sink::{AuditSink, LocalSink, StreamId};
use ccsd_audit::verifier::{object_bytes, EpochInfo, Refusal, Verifier};
use ccsd_core::audit::{genesis_hash, AuditSigner, SignedAudit};
use ccsd_core::receipt::ReceiptIssuer;

struct Epoch {
    stream: StreamId,
    signer: AuditSigner,
    records: Vec<SignedAudit>,
    prev_head: [u8; 32],
}

impl Epoch {
    fn new(epoch: u64, n: u64, prev_head: [u8; 32]) -> Self {
        let stream = StreamId { epoch, ..stream(1) };
        let signer = AuditSigner::generate().unwrap();
        let mut records: Vec<SignedAudit> = Vec::new();
        for i in 1..=n {
            let prev = records
                .last()
                .map(|r| r.hash())
                .unwrap_or_else(|| genesis_hash(&STORE, stream.incarnation, epoch, &prev_head));
            records.push(signer.sign(&record(stream, i, prev)));
        }
        Epoch {
            stream,
            signer,
            records,
            prev_head,
        }
    }

    fn head(&self) -> [u8; 32] {
        self.records.last().map_or(self.prev_head, |r| r.hash())
    }

    fn info(&self) -> EpochInfo {
        EpochInfo {
            audit_key: self.signer.public_key(),
            prev_head: self.prev_head,
            records: self.records.len() as u64,
            head_hash: self.records.last().map_or([0; 32], |r| r.hash()),
        }
    }

    fn ship(&self, sink: &LocalSink, upto: usize) {
        for (i, r) in self.records.iter().take(upto).enumerate() {
            sink.append(self.stream, i as u64 + 1, &object_bytes(r))
                .unwrap();
        }
    }
}

fn verifier(sink: LocalSink) -> Verifier {
    Verifier::new(
        Box::new(sink),
        [0; 65],
        [0; 32],
        ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap(),
    )
}

fn two_epochs() -> (Epoch, Epoch) {
    let one = Epoch::new(1, 3, [0; 32]);
    let two = Epoch::new(2, 2, one.head());
    (one, two)
}

fn all(a: &Epoch, b: &Epoch) -> Vec<(StreamId, EpochInfo)> {
    vec![(a.stream, a.info()), (b.stream, b.info())]
}

#[test]
fn a_receipt_for_the_new_epoch_needs_the_earlier_epoch_retained_and_chained() {
    let d = scratch("ep-ok");
    let sink = LocalSink::open(&d).unwrap();
    let (one, two) = two_epochs();
    one.ship(&sink, 3);
    two.ship(&sink, 2);
    let mut v = verifier(sink);
    v.set_epochs(all(&one, &two)).unwrap();
    // Two keys, two epochs: both verify, and the chain runs across them.
    assert!(v
        .request_receipt(two.stream, 2, two.records[1].hash(), 1)
        .is_ok());
    assert!(v
        .request_receipt(one.stream, 3, one.records[2].hash(), 1)
        .is_ok());
}

#[test]
fn an_earlier_epoch_not_retained_in_full_refuses_a_receipt_for_the_new_one() {
    let d = scratch("ep-missing");
    let sink = LocalSink::open(&d).unwrap();
    let (one, two) = two_epochs();
    // Epoch 1 is retained only to record 2 of 3. Epoch 2 is retained in full.
    one.ship(&sink, 2);
    two.ship(&sink, 2);
    let mut v = verifier(sink);
    v.set_epochs(all(&one, &two)).unwrap();
    assert!(matches!(
        v.request_receipt(two.stream, 2, two.records[1].hash(), 1),
        Err(Refusal::EarlierEpoch { epoch: 1, .. })
    ));
}

#[test]
fn an_epoch_whose_genesis_does_not_bind_the_earlier_head_is_refused() {
    let d = scratch("ep-chain");
    let sink = LocalSink::open(&d).unwrap();
    let one = Epoch::new(1, 3, [0; 32]);
    // Epoch 2 claims a genesis over a head that is not epoch 1's.
    let two = Epoch::new(2, 2, [0x55; 32]);
    one.ship(&sink, 3);
    two.ship(&sink, 2);
    let mut v = verifier(sink);
    v.set_epochs(all(&one, &two)).unwrap();
    assert!(matches!(
        v.request_receipt(two.stream, 2, two.records[1].hash(), 1),
        Err(Refusal::EpochChain { epoch: 2 })
    ));
}

#[test]
fn a_record_signed_under_another_key_than_core_named_is_refused() {
    let d = scratch("ep-key");
    let sink = LocalSink::open(&d).unwrap();
    let (one, two) = two_epochs();
    one.ship(&sink, 3);
    two.ship(&sink, 2);
    let mut v = verifier(sink);
    // Core names epoch 1's key for epoch 2.
    let mut wrong = two.info();
    wrong.audit_key = one.signer.public_key();
    v.set_epochs([(one.stream, one.info()), (two.stream, wrong)])
        .unwrap();
    assert!(matches!(
        v.request_receipt(two.stream, 1, two.records[0].hash(), 1),
        Err(Refusal::BadSignature { sequence: 1 })
    ));
}

#[test]
fn an_epoch_key_core_names_cannot_change_later_and_an_unknown_epoch_gets_no_receipt() {
    let d = scratch("ep-fixed");
    let sink = LocalSink::open(&d).unwrap();
    let (one, two) = two_epochs();
    one.ship(&sink, 3);
    let mut v = verifier(sink);
    v.set_epochs([(one.stream, one.info())]).unwrap();
    let mut changed = one.info();
    changed.audit_key = two.signer.public_key();
    assert_eq!(
        v.set_epochs([(one.stream, changed)]),
        Err(Refusal::EpochChanged { epoch: 1 })
    );
    // Epoch 2 was never named.
    assert!(matches!(
        v.request_receipt(two.stream, 1, [0; 32], 1),
        Err(Refusal::UnknownEpoch { epoch: 2 })
    ));
}
