mod common;
use common::*;

use std::os::unix::fs::PermissionsExt;

use ccsd_audit::sink::{AuditSink, LocalSink, SinkError};
use ccsd_audit::verifier::{object_bytes, Alarm, Refusal, Verifier};
use ccsd_core::audit::SignedAudit;
use ccsd_core::platform::Profile;
use ccsd_core::receipt::{
    PinnedKey, ReceiptConfig, ReceiptIssuer, ReceiptTracker, Rejection, SignedReceipt,
};

const NOW: u64 = 5000;

/// Review finding (ccsd-m5-independent-security-review): after the verifier had
/// checked a stream up to sequence 3, a request for sequence 2 with the right
/// hash was refused as a hash mismatch, because the cached height's hash was
/// compared instead of the hash of the record asked about. It failed closed, so
/// a retry for an older record could never be answered.
#[test]
fn a_receipt_for_an_older_record_than_the_verified_height_is_answered_with_that_record() {
    let d = scratch("older-rec");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 3);
    fill(&sink, &c, 3);
    let mut v = verifier(sink, &c);
    v.request_receipt(c.stream, 3, c.hash(3), NOW).unwrap();
    let r2 = v.request_receipt(c.stream, 2, c.hash(2), NOW);
    assert!(r2.is_ok(), "{r2:?}");
    // A wrong claim for an older record is still refused.
    assert_eq!(
        v.request_receipt(c.stream, 2, c.hash(3), NOW).unwrap_err(),
        Refusal::HashMismatch { sequence: 2 }
    );
}

fn issuer() -> ReceiptIssuer {
    ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap()
}

fn verifier(sink: LocalSink, chain: &Chain) -> Verifier {
    Verifier::new(Box::new(sink), chain.signer.public_key(), [0; 32], issuer())
}

fn tracker(inc: u64) -> ReceiptTracker {
    let cfg = ReceiptConfig::new(
        STORE,
        inc,
        1,
        vec![PinnedKey {
            key_id: KEY_ID,
            public_key: issuer().public_key(),
        }],
        Profile::Hardened,
    );
    ReceiptTracker::new(cfg, NOW).unwrap()
}

fn fill(sink: &LocalSink, c: &Chain, upto: u64) {
    for s in 1..=upto {
        sink.append(c.stream, s, &c.object(s)).unwrap();
    }
}

#[test]
fn sink_refuses_overwrite_truncate_and_delete_through_its_interface() {
    let d = scratch("iface");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 2);
    fill(&sink, &c, 2);
    assert_eq!(sink.overwrite(c.stream, 1, b"x"), Err(SinkError::Immutable));
    assert_eq!(sink.truncate(c.stream, 1, 0), Err(SinkError::Immutable));
    assert_eq!(sink.delete(c.stream, 1), Err(SinkError::Immutable));
    // Other bytes at a retained sequence are refused, the same bytes are a retry.
    assert_eq!(
        sink.append(c.stream, 1, &c.object(2)),
        Err(SinkError::Immutable)
    );
    assert_eq!(sink.append(c.stream, 1, &c.object(1)), Ok(()));
    assert_eq!(sink.read(c.stream, 1).unwrap(), c.object(1));
}

#[test]
fn sink_refuses_overwrite_truncate_and_delete_by_its_on_disk_mode() {
    let d = scratch("disk");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 1);
    fill(&sink, &c, 1);
    assert_eq!(
        std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let dir = d.join(format!(
        "{}-{:020}-{:020}",
        ccsd_audit::sink::hex(&STORE),
        1,
        1
    ));
    let file = dir.join(format!("{:020}.rec", 1));
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o500
    );
    assert!(std::fs::OpenOptions::new().write(true).open(&file).is_err());
    assert!(std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .is_err());
    assert!(std::fs::remove_file(&file).is_err());
    assert!(std::fs::File::create(dir.join("new.rec")).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), c.object(1));
    // A directory others can enter is refused at open.
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(LocalSink::open(&d).is_err());
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_retained_record_gets_a_receipt_core_accepts() {
    let d = scratch("ok");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(3, 4);
    fill(&sink, &c, 4);
    let mut v = verifier(sink, &c);
    let r: SignedReceipt = v.request_receipt(c.stream, 4, c.hash(4), NOW).unwrap();
    // The proof that matters: core's own receipt library takes the receipt.
    let mut t = tracker(3);
    t.note_head(4, NOW);
    assert_eq!(t.accept(&r, &c, NOW), Ok(4));
    assert_eq!(t.acknowledged(), 4);
    // Core refuses it for another incarnation.
    let mut other = tracker(4);
    assert_eq!(other.accept(&r, &c, NOW), Err(Rejection::WrongIncarnation));
}

#[test]
fn no_receipt_for_a_record_that_is_not_retained() {
    let d = scratch("missing");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 3);
    fill(&sink, &c, 2);
    let mut v = verifier(sink, &c);
    assert_eq!(
        v.request_receipt(c.stream, 3, c.hash(3), NOW),
        Err(Refusal::NotRetained { sequence: 3 })
    );
    // A shipper that lies about the hash gets nothing either.
    assert_eq!(
        v.request_receipt(c.stream, 2, c.hash(1), NOW),
        Err(Refusal::HashMismatch { sequence: 2 })
    );
}

#[test]
fn no_receipt_across_a_gap() {
    let d = scratch("gap");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 4);
    sink.append(c.stream, 1, &c.object(1)).unwrap();
    sink.append(c.stream, 2, &c.object(2)).unwrap();
    sink.append(c.stream, 4, &c.object(4)).unwrap();
    let mut v = verifier(sink, &c);
    assert_eq!(
        v.request_receipt(c.stream, 4, c.hash(4), NOW),
        Err(Refusal::Gap { sequence: 3 })
    );
    // The part before the gap is still confirmable.
    assert!(v.request_receipt(c.stream, 2, c.hash(2), NOW).is_ok());
}

#[test]
fn no_receipt_for_a_fork() {
    let d = scratch("fork");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 2);
    fill(&sink, &c, 2);
    // A properly signed record 3 that chains to a hash other than record 2's.
    let forged = c.signer.sign(&record(c.stream, 3, [0xAB; 32]));
    sink.append(c.stream, 3, &object_bytes(&forged)).unwrap();
    let mut v = verifier(sink, &c);
    assert_eq!(
        v.request_receipt(c.stream, 3, forged.hash(), NOW),
        Err(Refusal::Fork { sequence: 3 })
    );
}

#[test]
fn no_receipt_for_a_bad_signature() {
    let d = scratch("sig");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 3);
    fill(&sink, &c, 2);
    let mut bad: SignedAudit = c.records[2].clone();
    bad.signature[5] ^= 1;
    sink.append(c.stream, 3, &object_bytes(&bad)).unwrap();
    let mut v = verifier(sink, &c);
    assert_eq!(
        v.request_receipt(c.stream, 3, bad.hash(), NOW),
        Err(Refusal::BadSignature { sequence: 3 })
    );
    // A record signed by another key is the same.
    let d2 = scratch("sig2");
    let sink2 = LocalSink::open(&d2).unwrap();
    let evil = Chain::new(1, 1);
    sink2.append(evil.stream, 1, &evil.object(1)).unwrap();
    let mut v2 = verifier(sink2, &c);
    assert_eq!(
        v2.request_receipt(evil.stream, 1, evil.hash(1), NOW),
        Err(Refusal::BadSignature { sequence: 1 })
    );
}

#[test]
fn the_verifier_alarms_when_an_older_incarnation_advances() {
    let d = scratch("old");
    let sink = LocalSink::open(&d).unwrap();
    let mut old = Chain::new(1, 2);
    let new = Chain::new(2, 1);
    fill(&sink, &old, 2);
    sink.append(new.stream, 1, &new.object(1)).unwrap();
    let mut v = verifier(sink, &old);
    // The newer stream counts only once its record 1 verifies under a key
    // the verifier was given: here the pinned key of the restarted core.
    assert_eq!(
        v.scan().unwrap(),
        vec![Alarm::UnverifiedStream { stream: new.stream }]
    );
    v.set_audit_key(new.signer.public_key());
    // First sight of the old stream: frozen at 2, no alarm.
    assert_eq!(v.scan().unwrap(), vec![]);
    old.push();
    // The shipper of the old incarnation advances.
    let sink2 = LocalSink::open(&d).unwrap();
    sink2.append(old.stream, 3, &old.object(3)).unwrap();
    assert_eq!(
        v.scan().unwrap(),
        vec![Alarm::OldIncarnationAdvanced {
            stream: old.stream,
            sequence: 3
        }]
    );
    // No receipt for the old incarnation either.
    assert_eq!(
        v.request_receipt(old.stream, 3, old.hash(3), NOW),
        Err(Refusal::OldIncarnation)
    );
}

#[cfg(feature = "test-defeat-verifier-readback")]
#[test]
fn defeat_a_verifier_that_signs_without_reading_back_signs_for_a_missing_record() {
    let d = scratch("defeat");
    let sink = LocalSink::open(&d).unwrap();
    let c = Chain::new(1, 3);
    fill(&sink, &c, 2);
    let mut v = verifier(sink, &c);
    assert!(v.request_receipt(c.stream, 3, c.hash(3), NOW).is_err());
    v.sign_without_readback = true;
    // The missing-record test above would now fail: a receipt is signed for a
    // record the sink never retained, and core accepts it.
    let r = v.request_receipt(c.stream, 3, c.hash(3), NOW).unwrap();
    let mut t = tracker(1);
    t.note_head(3, NOW);
    assert_eq!(t.accept(&r, &c, NOW), Ok(3));
}

/// Review finding R1 (ccsd-review-verifier-newer-incarnation-from-authenticated-source):
/// a stream id any sink peer names at incarnation `u64::MAX` once made every
/// receipt for the live stream `OldIncarnation` and froze it. Now a newer
/// incarnation counts only when its record 1 verifies under a key the verifier
/// holds from an authenticated source.
#[test]
fn junk_at_a_newer_incarnation_refuses_no_receipt_and_freezes_nothing() {
    let d = scratch("junk-newer");
    let sink = LocalSink::open(&d).unwrap();
    let mut live = Chain::new(1, 2);
    fill(&sink, &live, 2);
    let junk = ccsd_audit::sink::StreamId {
        store_id: STORE,
        incarnation: u64::MAX,
        epoch: 0,
    };
    sink.append(junk, 1, b"junk").unwrap();
    // A record signed by a key nobody named, at every future epoch, is junk too.
    let evil = Chain::new(u64::MAX, 1);
    sink.append(evil.stream, 1, &evil.object(1)).unwrap();
    let mut v = verifier(sink, &live);
    assert!(v.request_receipt(live.stream, 2, live.hash(2), NOW).is_ok());
    let unverified = vec![
        Alarm::UnverifiedStream { stream: junk },
        Alarm::UnverifiedStream {
            stream: evil.stream,
        },
    ];
    let mut got = v.scan().unwrap();
    got.sort_by_key(|a| format!("{a:?}"));
    assert_eq!(got, unverified);
    // The live stream advances: no OldIncarnationAdvanced, still receipted.
    live.push();
    let sink2 = LocalSink::open(&d).unwrap();
    sink2.append(live.stream, 3, &live.object(3)).unwrap();
    sink2.append(junk, 2, b"more junk").unwrap();
    let mut got = v.scan().unwrap();
    got.sort_by_key(|a| format!("{a:?}"));
    assert_eq!(got, unverified, "the live stream is not frozen");
    assert!(v.request_receipt(live.stream, 3, live.hash(3), NOW).is_ok());
}

#[cfg(feature = "test-defeat-incarnation-by-name")]
#[test]
fn defeat_the_directory_name_rule_refuses_the_live_stream_for_junk() {
    let d = scratch("junk-defeat");
    let sink = LocalSink::open(&d).unwrap();
    let live = Chain::new(1, 2);
    fill(&sink, &live, 2);
    let junk = ccsd_audit::sink::StreamId {
        store_id: STORE,
        incarnation: u64::MAX,
        epoch: 0,
    };
    sink.append(junk, 1, b"junk").unwrap();
    let mut v = verifier(sink, &live);
    v.incarnation_by_name = true;
    // The test above would fail: the live stream is refused for good.
    assert_eq!(
        v.request_receipt(live.stream, 2, live.hash(2), NOW),
        Err(Refusal::OldIncarnation)
    );
}
