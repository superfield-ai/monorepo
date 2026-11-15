use super::*;
use std::collections::HashMap;

const STORE: [u8; 16] = [7; 16];
const KEY_ID: [u8; 16] = [9; 16];

struct Log(HashMap<u64, [u8; 32]>);

impl RecordLog for Log {
    fn record_hash(&self, s: u64) -> Option<[u8; 32]> {
        self.0.get(&s).copied()
    }
}

fn hash_of(s: u64) -> [u8; 32] {
    Sha256::digest(s.to_le_bytes()).into()
}

fn log(n: u64) -> Log {
    Log((1..=n).map(|s| (s, hash_of(s))).collect())
}

fn issuer() -> ReceiptIssuer {
    ReceiptIssuer::from_seed(&[1; 32], KEY_ID).unwrap()
}

fn cfg(profile: Profile) -> ReceiptConfig {
    let i = issuer();
    ReceiptConfig::new(
        STORE,
        3,
        2,
        vec![PinnedKey {
            key_id: KEY_ID,
            public_key: i.public_key(),
        }],
        profile,
    )
}

fn tracker() -> ReceiptTracker {
    ReceiptTracker::new(cfg(Profile::Development), 1_000).unwrap()
}

fn good(seq: u64, at: u64) -> Receipt {
    Receipt {
        store_id: STORE,
        store_incarnation: 3,
        stream_epoch: 2,
        sequence: seq,
        record_hash: hash_of(seq),
        retained_at: at,
        receipt_key_id: KEY_ID,
    }
}

fn last_rejection(t: &mut ReceiptTracker) -> Rejection {
    match t.take_events().pop() {
        Some(ReceiptEvent::Rejected { reason, .. }) => reason,
        other => panic!("not a rejection: {other:?}"),
    }
}

#[test]
fn a_valid_receipt_advances_and_the_sequence_never_moves_backwards() {
    let mut t = tracker();
    let l = log(10);
    assert_eq!(t.accept(&issuer().sign(good(5, 1_000)), &l, 1_000), Ok(5));
    assert_eq!(t.acknowledged(), 5);
    assert_eq!(
        t.accept(&issuer().sign(good(3, 1_000)), &l, 1_000),
        Err(Rejection::NotAboveCurrent)
    );
    assert_eq!(
        t.accept(&issuer().sign(good(5, 1_000)), &l, 1_000),
        Err(Rejection::NotAboveCurrent)
    );
    assert_eq!(t.acknowledged(), 5);
    assert_eq!(t.accept(&issuer().sign(good(9, 1_001)), &l, 1_001), Ok(9));
}

#[test]
fn each_rejection_rule_ignores_the_receipt_and_audits_receipt_rejected() {
    let l = log(10);
    let i = issuer();
    let mut cases: Vec<(SignedReceipt, Rejection)> = Vec::new();
    let mut r = good(5, 1_000);
    r.store_id = [8; 16];
    cases.push((i.sign(r), Rejection::WrongStore));
    let mut r = good(5, 1_000);
    r.store_incarnation = 2;
    cases.push((i.sign(r), Rejection::WrongIncarnation));
    let mut r = good(5, 1_000);
    r.stream_epoch = 1;
    cases.push((i.sign(r), Rejection::WrongEpoch));
    let mut r = good(5, 1_000);
    r.record_hash = [0; 32];
    cases.push((i.sign(r), Rejection::HashMismatch));
    cases.push((i.sign(good(11, 1_000)), Rejection::UnknownSequence));
    cases.push((i.sign(good(5, 1_031)), Rejection::RetainedOutsideSkew));
    cases.push((i.sign(good(5, 969)), Rejection::RetainedOutsideSkew));
    let mut forged = i.sign(good(5, 1_000));
    forged.signature[0] ^= 1;
    cases.push((forged, Rejection::BadSignature));
    let mut tampered = i.sign(good(5, 1_000));
    let mut body = good(6, 1_000);
    body.receipt_key_id = KEY_ID;
    tampered.bytes = body.encode();
    cases.push((tampered, Rejection::BadSignature));
    let other = ReceiptIssuer::from_seed(&[2; 32], [4; 16]).unwrap();
    cases.push((other.sign(good(5, 1_000)), Rejection::UnpinnedKey));
    // Another issuer signing under the pinned key id still fails its signature.
    let imposter = ReceiptIssuer::from_seed(&[2; 32], KEY_ID).unwrap();
    cases.push((imposter.sign(good(5, 1_000)), Rejection::BadSignature));
    cases.push((
        SignedReceipt {
            bytes: vec![1, 2, 3],
            signature: [0; 64],
        },
        Rejection::Malformed,
    ));
    for (signed, want) in cases {
        let mut t = tracker();
        assert_eq!(t.accept(&signed, &l, 1_000), Err(want), "{want:?}");
        assert_eq!(t.acknowledged(), 0, "{want:?} must not advance");
        assert_eq!(last_rejection(&mut t), want);
        let (action, outcome, _) = ReceiptEvent::Rejected {
            reason: want,
            sequence: 5,
        }
        .audit_parts();
        assert_eq!(action, Action::ReceiptRejected);
        assert!(outcome >= OUTCOME_DENIED_BASE);
    }
}

#[test]
fn skew_edges_are_inclusive() {
    let l = log(5);
    let mut t = tracker();
    assert_eq!(t.accept(&issuer().sign(good(2, 1_030)), &l, 1_000), Ok(2));
    assert_eq!(t.accept(&issuer().sign(good(3, 970)), &l, 1_000), Ok(3));
}

#[test]
fn an_old_receipt_replayed_after_a_newer_one_is_ignored() {
    let l = log(10);
    let mut t = tracker();
    let old = issuer().sign(good(4, 1_000));
    t.accept(&old, &l, 1_000).unwrap();
    t.accept(&issuer().sign(good(8, 1_000)), &l, 1_000).unwrap();
    assert_eq!(t.accept(&old, &l, 1_001), Err(Rejection::NotAboveCurrent));
    assert_eq!(t.acknowledged(), 8);
}

#[test]
fn the_deadlines_alert_at_10_deny_at_60_and_a_receipt_lifts_the_denial() {
    let l = log(10);
    let mut t = tracker();
    assert_eq!(t.health(1_000), Health::Ok, "nothing unacknowledged");
    t.note_head(4, 1_000);
    assert_eq!(t.health(1_009), Health::Ok);
    assert_eq!(t.health(1_010), Health::Alert);
    assert_eq!(t.health(1_059), Health::Alert);
    assert_eq!(t.gate(1_059), Ok(()));
    assert_eq!(t.health(1_060), Health::Deny);
    assert_eq!(t.gate(1_060), Err(Health::Deny));
    // A later valid receipt that covers the head lifts the denial.
    t.accept(&issuer().sign(good(4, 1_070)), &l, 1_070).unwrap();
    assert_eq!(t.gate(1_070), Ok(()));
    assert_eq!(t.health(1_500), Health::Ok, "caught up: no lag");
    // A new record starts the lag clock again.
    t.note_head(5, 1_500);
    assert_eq!(t.health(1_559), Health::Alert);
    assert_eq!(t.health(1_560), Health::Deny);
}

#[test]
fn a_partial_receipt_restarts_the_deadline_without_covering_the_head() {
    let l = log(10);
    let mut t = tracker();
    t.note_head(8, 1_000);
    t.accept(&issuer().sign(good(2, 1_055)), &l, 1_055).unwrap();
    assert_eq!(t.health(1_060), Health::Ok);
    assert_eq!(t.health(1_065), Health::Alert);
    assert_eq!(t.health(1_115), Health::Deny);
}

#[test]
fn a_rejected_receipt_does_not_reset_the_deadline() {
    let l = log(10);
    let mut t = tracker();
    t.note_head(4, 1_000);
    let mut r = good(4, 1_059);
    r.record_hash = [0; 32];
    assert!(t.accept(&issuer().sign(r), &l, 1_059).is_err());
    assert_eq!(t.health(1_060), Health::Deny);
}

#[test]
fn a_backwards_clock_is_not_believed() {
    let mut t = tracker();
    t.note_head(4, 1_000);
    assert_eq!(t.health(1_061), Health::Deny);
    assert_eq!(
        t.health(900),
        Health::Deny,
        "a set-back clock revives nothing"
    );
}

#[test]
fn a_restart_with_an_unknown_backlog_age_fails_closed() {
    let l = log(10);
    let mut t = ReceiptTracker::restarted(cfg(Profile::Hardened), 5_000, 6).unwrap();
    assert_eq!(t.gate(5_000), Err(Health::Deny));
    t.accept(&issuer().sign(good(6, 5_001)), &l, 5_001).unwrap();
    assert_eq!(t.gate(5_001), Ok(()));
}

#[test]
fn development_shipper_trust_is_declared_and_reported() {
    let mut c = cfg(Profile::Development);
    c.trust = Trust::DevelopmentShipperAck;
    let mut t = ReceiptTracker::new(c, 1_000).unwrap();
    let ev = t.take_events();
    assert_eq!(
        ev,
        vec![ReceiptEvent::TrustDeclared {
            trust: Trust::DevelopmentShipperAck
        }]
    );
    let (action, outcome, _) = ev[0].audit_parts();
    assert_eq!(action, Action::ReceiptTrust);
    assert_eq!(outcome, crate::audit::OUTCOME_ALLOWED_DEVELOPMENT_RESET);
    assert_eq!(t.accept_shipper_ack(5, 1_000), Ok(5));
    assert_eq!(
        t.accept_shipper_ack(4, 1_000),
        Err(Rejection::NotAboveCurrent)
    );
    let rep = t.report(1_000);
    assert_eq!(rep.trust, Trust::DevelopmentShipperAck);
    assert!(rep.statement.starts_with("DEVELOPMENT"));
}

#[test]
fn the_hardened_profile_refuses_the_shipper_trust_and_ignores_its_ack() {
    let mut c = cfg(Profile::Hardened);
    c.trust = Trust::DevelopmentShipperAck;
    assert_eq!(
        ReceiptTracker::new(c, 1_000).err(),
        Some(StartRefusal::ShipperAckInHardened)
    );
    // A receipts-only tracker, hardened or not, ignores the shipper's ack.
    for p in [Profile::Hardened, Profile::Development] {
        let mut t = ReceiptTracker::new(cfg(p), 1_000).unwrap();
        assert!(t.take_events().is_empty());
        assert_eq!(
            t.accept_shipper_ack(5, 1_000),
            Err(Rejection::ShipperAckNotTrusted)
        );
        assert_eq!(t.acknowledged(), 0);
        assert_eq!(last_rejection(&mut t), Rejection::ShipperAckNotTrusted);
        assert!(!t.report(1_000).statement.starts_with("DEVELOPMENT"));
    }
}

#[test]
fn receipt_bytes_are_deterministic_and_non_canonical_bytes_are_refused() {
    let r = good(5, 1_000);
    assert_eq!(Receipt::decode(&r.encode()), Ok(r.clone()));
    let mut b = r.encode();
    b.push(0);
    assert!(Receipt::decode(&b).is_err());
}

// Defeat runs: with the test-only switch core believes an unsigned or
// shipper-only acknowledgement. The tests above are the ones this breaks.
#[test]
fn defeat_run_an_unsigned_ack_is_believed_and_the_60_s_deny_never_fires() {
    let l = log(10);
    let mut c = cfg(Profile::Hardened);
    c.defeat_trust_unsigned_ack = true;
    let mut t = ReceiptTracker::new(c, 1_000).unwrap();
    // A forged receipt (bad signature, unpinned key) now advances.
    let other = ReceiptIssuer::from_seed(&[2; 32], [4; 16]).unwrap();
    let mut forged = other.sign(good(5, 1_000));
    forged.signature = [0; 64];
    assert_eq!(
        t.accept(&forged, &l, 1_000),
        Ok(5),
        "forged receipt believed"
    );
    // A shipper-only ack in a receipts-only hardened tracker advances too.
    t.note_head(9, 1_000);
    assert_eq!(t.accept_shipper_ack(9, 1_001), Ok(9));
    // The shipper discarded the records yet core never denies.
    assert_eq!(t.gate(9_999), Ok(()), "the 60 s deny never fires");
}
