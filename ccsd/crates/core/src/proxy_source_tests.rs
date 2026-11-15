//! Proxy event source tests. The writer is a fixture: an in-test caller of
//! [`ProxyStream::push`]. No proxy process emits these events, no socket or
//! file feeds the queue, and every secret is a synthetic marker. Advisory
//! evidence: it shows what this adapter does for each stream condition.

use ccsd_scanner::{Detector, Fingerprints};
use zeroize::Zeroizing;

use super::*;

const ID: &str = "proxy-events";
const SECRET: &str = "SYNTHETIC-STATIC-KEY-7f3a91c2d4e6b8a05c1f-do-not-leak";

fn ev(i: u64) -> ProxyEvent {
    ProxyEvent {
        request_id: 1000 + i,
        session_id: [0xab; 16],
        destination: "api.example.com:443".to_string(),
        status: 200,
        request_bytes: 120,
        response_bytes: 4096,
        time_ms: 1_700_000_000_000 + i,
    }
}

fn record_len() -> usize {
    ev(1).encode().unwrap().len()
}

fn receipt_for(b: &Batch) -> Receipt {
    Receipt {
        through: b.through,
        generation: b.generation,
        scan_digest: b.scan_digest,
        detector_version: ccsd_scanner::DETECTOR_VERSION,
        incidents: 0,
        incidents_durable: true,
        gaps_acknowledged: b.gaps.iter().map(|g| g.seq).collect(),
    }
}

fn open(stream: &ProxyStream) -> ProxySource {
    let mut s = ProxySource::new(ID, stream.clone(), 1_000, 1 << 20);
    s.open(None).unwrap();
    s
}

fn take(s: &mut ProxySource) -> Batch {
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    s.ack(&receipt_for(&b)).unwrap();
    b
}

fn detector() -> Detector {
    let mut fp = Fingerprints::new([0x5a; 32]);
    let mut secret = Zeroizing::new(SECRET.as_bytes().to_vec());
    fp.register([0x21; 16], &mut secret).unwrap();
    Detector::new(fp)
}

#[test]
fn an_event_round_trips_and_the_format_is_versioned() {
    let e = ev(7);
    let wire = e.encode().unwrap();
    assert!(wire.starts_with(b"ccsd-proxy-event/1 1007 "));
    assert!(wire.ends_with(b"\n"));
    assert!(wire.len() <= MAX_RECORD_BYTES);
    assert_eq!(ProxyEvent::decode(&wire).unwrap(), e);
    assert_eq!(FORMAT_VERSION, 1);
}

#[test]
fn the_format_has_no_field_for_a_header_or_a_credential() {
    // Eight fields, and a ninth is a malformed record, not a longer one.
    let mut wire = ev(1).encode().unwrap();
    wire.truncate(wire.len() - 1);
    wire.extend_from_slice(b" Authorization:");
    assert_eq!(ProxyEvent::decode(&wire), Err(RecordFault::Fields));
    // The destination is held to host-name characters, so a credential in
    // base64, with `_`, `+`, `=` or `/`, cannot be encoded or decoded.
    for bad in [
        "ghp_abcdef.example.com",
        "a/b",
        "x=y",
        "key+1.example.com",
        "",
        "a..b",
        "-a.com",
        "a.com:0",
        "a.com:99999",
        "a.com:",
    ] {
        let mut e = ev(1);
        e.destination = bad.to_string();
        assert_eq!(e.encode(), Err(RecordFault::Destination), "{bad}");
    }
}

#[test]
fn decode_faults_name_the_reason_and_carry_no_record_text() {
    let good = String::from_utf8(ev(1).encode().unwrap()).unwrap();
    let good = good.trim_end();
    let swap = |from: &str, to: &str| good.replacen(from, to, 1).into_bytes();
    assert_eq!(
        ProxyEvent::decode(&swap("/1", "/2")),
        Err(RecordFault::Version)
    );
    assert_eq!(
        ProxyEvent::decode(b"ccsd-proxy-event/1 1"),
        Err(RecordFault::Fields)
    );
    assert_eq!(
        ProxyEvent::decode(&swap(" 200 ", " +200 ")),
        Err(RecordFault::Number)
    );
    assert_eq!(
        ProxyEvent::decode(&swap(" 200 ", " 99 ")),
        Err(RecordFault::Number)
    );
    assert_eq!(
        ProxyEvent::decode(&swap("abab", "ABAB")),
        Err(RecordFault::Session)
    );
    assert_eq!(ProxyEvent::decode(&[0xff, 0xfe]), Err(RecordFault::NotUtf8));
    assert_eq!(
        ProxyEvent::decode(&vec![b'a'; MAX_RECORD_BYTES + 1]),
        Err(RecordFault::Oversize)
    );
}

#[test]
fn only_whole_records_are_served_and_a_split_record_waits_for_its_newline() {
    let stream = ProxyStream::new(1 << 16);
    let mut s = open(&stream);
    let wire = ev(1).encode().unwrap();
    stream.push(&wire[..30]);
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.through, b.from, "an unfinished record is not served");
    assert!(b.bytes.is_empty() && !b.end_of_stream);
    s.ack(&receipt_for(&b)).unwrap();
    stream.push(&wire[30..]);
    stream.push_event(&ev(2)).unwrap();
    let b = take(&mut s);
    assert_eq!(
        s.last_events()
            .iter()
            .map(|e| e.request_id)
            .collect::<Vec<_>>(),
        [1001, 1002]
    );
    assert_eq!(b.through.offset as usize, 2 * wire.len());
    assert!(b.gaps.is_empty());
    assert_eq!(s.coverage().events_decoded, 2);
    assert!(s.coverage().complete);
    assert!(s.health(1_000).is_healthy());
}

#[test]
fn a_malformed_record_is_a_counted_gap_the_receipt_must_name_and_its_bytes_are_still_served() {
    let stream = ProxyStream::new(1 << 16);
    let mut s = open(&stream);
    stream.push_event(&ev(1)).unwrap();
    stream.push(b"this is not an event\n");
    stream.push(b"ccsd-proxy-event/9 1 x y z\n");
    stream.push_event(&ev(2)).unwrap();
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    assert!(
        b.bytes.windows(8).any(|w| w == b"not an e"),
        "raw bytes are served"
    );
    assert_eq!(b.gaps.len(), 1);
    assert_eq!(b.gaps[0].kind, GapKind::MalformedRecord);
    assert_eq!(b.gaps[0].at.offset as usize, record_len());
    assert_eq!(
        b.gaps[0].bytes_lost as usize,
        b"this is not an event\n".len() + b"ccsd-proxy-event/9 1 x y z\n".len()
    );
    assert_eq!(s.last_events().len(), 2, "the good records still decode");
    // Unnamed, the cursor does not pass it.
    let mut bare = receipt_for(&b);
    bare.gaps_acknowledged.clear();
    assert_eq!(s.ack(&bare), Err(SourceFault::GapNotAcknowledged));
    assert_eq!(s.health(1_000), SourceHealth::Gap { gaps: 1 });
    // A re-read names the same record, so a replayed ack still works.
    let again = s.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(again.gaps[0].seq, b.gaps[0].seq);
    s.ack(&receipt_for(&again)).unwrap();
    let c = s.coverage();
    assert_eq!(
        (c.events_decoded, c.malformed_records, c.oversize_records),
        (2, 2, 0)
    );
    assert!(
        !c.complete,
        "a record that did not decode is not complete coverage"
    );
}

#[test]
fn an_oversize_record_is_one_counted_gap_across_batches_and_the_next_record_decodes() {
    let stream = ProxyStream::new(1 << 16);
    let mut s = open(&stream);
    stream.push_event(&ev(1)).unwrap();
    // 3000 bytes with no newline, then the newline, then a good record.
    stream.push(&vec![b'x'; 3000]);
    // The good record goes first, and the unfinished long one after it.
    let b = take(&mut s);
    assert!(b.gaps.is_empty());
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    let kinds: Vec<_> = b.gaps.iter().map(|g| g.kind).collect();
    assert_eq!(kinds, [GapKind::OversizeRecord]);
    s.ack(&receipt_for(&b)).unwrap();
    stream.push(b"yyy\n");
    stream.push_event(&ev(2)).unwrap();
    let b = take(&mut s);
    assert!(
        b.gaps.is_empty(),
        "the tail of the counted record is not a second gap"
    );
    assert_eq!(s.last_events()[0].request_id, 1002);
    let c = s.coverage();
    assert_eq!(
        (c.oversize_records, c.malformed_records, c.events_decoded),
        (1, 0, 2)
    );
    // A terminated line over the bound is oversize too.
    let mut long = vec![b'z'; MAX_RECORD_BYTES];
    long.push(b'\n');
    stream.push(&long);
    let b = take(&mut s);
    assert_eq!(b.gaps[0].kind, GapKind::OversizeRecord);
}

#[test]
fn overflow_drops_the_oldest_unread_bytes_and_records_the_byte_and_event_counts() {
    let n = record_len();
    let stream = ProxyStream::new(n * 4 + n / 2);
    let mut s = open(&stream);
    for i in 1..=10 {
        stream.push_event(&ev(i)).unwrap();
    }
    let total = (10 * n) as u64;
    assert!(
        matches!(s.health(1_000), SourceHealth::Gap { gaps } if gaps >= 1),
        "a queue that dropped unread bytes must not report healthy before any read"
    );
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    let over: Vec<&Gap> = b
        .gaps
        .iter()
        .filter(|g| g.kind == GapKind::Overflow)
        .collect();
    assert!(!over.is_empty());
    let lost: u64 = over.iter().map(|g| g.bytes_lost).sum();
    assert_eq!(
        lost + b.bytes.len() as u64,
        total,
        "every byte is served or counted lost"
    );
    assert_eq!(over[0].at.offset, 0);
    assert!(b.generation > 0, "a loss opens a new generation");
    // The partly dropped record is lost, not decoded as a fragment.
    assert!(b.gaps.iter().all(|g| g.kind == GapKind::Overflow));
    assert_eq!(
        s.last_events().len(),
        4,
        "the whole records that survived decode"
    );
    s.ack(&receipt_for(&b)).unwrap();
    let c = s.coverage();
    assert_eq!(c.dropped_bytes, lost);
    assert_eq!(
        c.dropped_events, 6,
        "records lost: six of ten, the cut one included"
    );
    assert!(!c.complete);
    assert!(stream.unacknowledged_drops().is_empty());
    // Complete is never claimed again, even after the gap is acknowledged
    // and clean records follow.
    stream.push_event(&ev(11)).unwrap();
    take(&mut s);
    assert!(!s.coverage().complete);
    assert!(s.health(1_000).is_healthy());
}

#[test]
fn bytes_the_reader_already_acknowledged_are_dropped_without_a_gap() {
    let n = record_len();
    let stream = ProxyStream::new(n * 3);
    let mut s = open(&stream);
    stream.push_event(&ev(1)).unwrap();
    stream.push_event(&ev(2)).unwrap();
    take(&mut s);
    for i in 3..=6 {
        stream.push_event(&ev(i)).unwrap();
        take(&mut s);
    }
    assert_eq!(s.coverage().dropped_bytes, 0);
    assert!(s.coverage().complete);
    assert!(s.health(1_000).is_healthy());
}

#[test]
fn a_slow_reader_never_pauses_the_writer() {
    let stream = ProxyStream::new(256);
    let s = open(&stream);
    for i in 0..8_000 {
        stream.push_event(&ev(i)).unwrap();
    }
    assert_eq!(stream.frontier() as usize, 8_000 * record_len());
    assert!(matches!(s.health(1_000), SourceHealth::Gap { .. }));
}

#[test]
fn a_restarted_reader_resumes_at_the_cursor_and_inherits_the_unacknowledged_loss() {
    let n = record_len();
    let stream = ProxyStream::new(n * 3);
    let mut s = open(&stream);
    stream.push_event(&ev(1)).unwrap();
    let first = take(&mut s);
    let cursor = Cursor {
        source: ID.to_string(),
        generation: first.generation,
        at: first.through,
    };
    stream.push_event(&ev(2)).unwrap();
    // The worker dies after reading ev(2), before it acknowledged.
    let _ = s.read_batch(MAX_BATCH_BYTES).unwrap();
    drop(s);
    let mut s2 = ProxySource::new(ID, stream.clone(), 2_000, 1 << 20);
    let at = s2.open(Some(&cursor)).unwrap();
    assert_eq!(at.at, first.through);
    let b = take(&mut s2);
    assert_eq!(
        s2.last_events()[0].request_id,
        1002,
        "the unacknowledged record is read again"
    );
    assert!(b.gaps.is_empty());
    // A loss nobody acknowledged is seen by the next reader.
    for i in 3..=9 {
        stream.push_event(&ev(i)).unwrap();
    }
    drop(s2);
    let cur = Cursor {
        source: ID.to_string(),
        generation: b.generation,
        at: b.through,
    };
    let mut s3 = ProxySource::new(ID, stream.clone(), 3_000, 1 << 20);
    s3.open(Some(&cur)).unwrap();
    let b3 = s3.read_batch(MAX_BATCH_BYTES).unwrap();
    assert!(b3
        .gaps
        .iter()
        .any(|g| g.kind == GapKind::Overflow && g.bytes_lost > 0));
}

#[test]
fn a_cursor_past_a_fresh_stream_is_a_restart_gap() {
    let stream = ProxyStream::new(1 << 16);
    stream.push_event(&ev(1)).unwrap();
    let n = record_len() as u64;
    let cursor = Cursor {
        source: ID.to_string(),
        generation: 3,
        at: Position {
            segment: 0,
            offset: n * 5,
        },
    };
    let mut s = ProxySource::new(ID, stream, 1_000, 1 << 20);
    let at = s.open(Some(&cursor)).unwrap();
    assert_eq!(at.at.offset, n);
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.gaps.len(), 1);
    assert_eq!(
        (b.gaps[0].kind, b.gaps[0].bytes_lost),
        (GapKind::Restart, n * 4)
    );
    assert_eq!(b.generation, 4);
}

#[test]
fn the_receipt_checks_are_those_of_the_other_adapters() {
    let stream = ProxyStream::new(1 << 16);
    let mut s = open(&stream);
    assert_eq!(
        s.ack(&Receipt {
            through: Position::default(),
            generation: 0,
            scan_digest: [0; 32],
            detector_version: 1,
            incidents: 0,
            incidents_durable: true,
            gaps_acknowledged: vec![]
        }),
        Err(SourceFault::NothingServed)
    );
    stream.push_event(&ev(1)).unwrap();
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    let mut r = receipt_for(&b);
    r.scan_digest = [9; 32];
    assert_eq!(s.ack(&r), Err(SourceFault::ScanNotOfRawBytes));
    let mut r = receipt_for(&b);
    r.incidents_durable = false;
    assert_eq!(s.ack(&r), Err(SourceFault::IncidentsNotDurable));
    let mut r = receipt_for(&b);
    r.generation += 1;
    assert_eq!(s.ack(&r), Err(SourceFault::StaleGeneration));
    let mut r = receipt_for(&b);
    r.through.segment = 1;
    assert_eq!(s.ack(&r), Err(SourceFault::ForeignOffsetSpace));
    let ok = s.ack(&receipt_for(&b)).unwrap();
    assert!(!ok.replayed);
    assert!(
        s.ack(&receipt_for(&b)).unwrap().replayed,
        "a lost reply is answered from the record"
    );
    s.close();
    assert_eq!(s.read_batch(1).unwrap_err(), SourceFault::Closed);
}

#[test]
fn a_secret_in_a_valid_destination_a_header_value_or_a_torn_record_is_still_scanned() {
    let stream = ProxyStream::new(1 << 16);
    let mut s = open(&stream);
    let det = detector();
    // 1. A destination that is syntactically valid and holds the secret.
    let mut e = ev(1);
    e.destination = SECRET.to_string();
    stream.push_event(&e).unwrap();
    let b = take(&mut s);
    assert_eq!(
        s.last_events().len(),
        1,
        "it decodes, because the format cannot tell"
    );
    assert_eq!(det.scan(&b.bytes[b.overlap..]).findings.len(), 1);
    // 2. A header value smuggled into the record: not an event at all, but
    // the bytes are scanned and the record is a counted gap.
    stream.push(
        format!(
            "ccsd-proxy-event/1 2 {} h.example 200 1 1 1 Authorization: Bearer {SECRET}\n",
            "ab".repeat(16)
        )
        .as_bytes(),
    );
    let b = take(&mut s);
    assert_eq!(det.scan(&b.bytes[b.overlap..]).findings.len(), 1);
    assert_eq!(b.gaps[0].kind, GapKind::MalformedRecord);
    // 3. An oversize record holding it.
    let mut big = vec![b'q'; 700];
    big.extend_from_slice(SECRET.as_bytes());
    big.push(b'\n');
    stream.push(&big);
    let b = take(&mut s);
    assert_eq!(det.scan(&b.bytes[b.overlap..]).findings.len(), 1);
    assert_eq!(b.gaps[0].kind, GapKind::OversizeRecord);
    // The gap records carry a position and a count, never the text.
    let shown = format!("{:?}", b.gaps);
    assert!(!shown.contains("SYNTHETIC"));
}

#[test]
fn defeat_run_a_queue_that_drops_silently_loses_bytes_and_says_nothing() {
    let n = record_len();
    // The real run first: the loss is recorded.
    let loud = ProxyStream::new(n * 2);
    let mut a = open(&loud);
    for i in 1..=8 {
        loud.push_event(&ev(i)).unwrap();
    }
    let b = a.read_batch(MAX_BATCH_BYTES).unwrap();
    assert!(b.gaps.iter().any(|g| g.kind == GapKind::Overflow));
    assert!(!a.coverage().complete);
    // The same traffic with the accounting turned off.
    let quiet = ProxyStream::new(n * 2);
    let mut d = ProxySource::new(ID, quiet.clone(), 1_000, 1 << 20);
    d.set_defeat(Defeat::DropSilently);
    d.open(None).unwrap();
    for i in 1..=8 {
        quiet.push_event(&ev(i)).unwrap();
    }
    quiet.push(b"junk line\n");
    let b = d.read_batch(MAX_BATCH_BYTES).unwrap();
    assert!(b.gaps.is_empty(), "under the defeat the loss is silent");
    d.ack(&receipt_for(&b)).unwrap();
    let c = d.coverage();
    assert_eq!((c.dropped_bytes, c.dropped_events), (0, 0));
    assert!(
        c.complete,
        "and the source claims complete scanning over a loss"
    );
    assert!(d.health(1_000).is_healthy());
}

#[test]
fn a_transport_loss_is_a_zero_byte_gap_the_receipt_must_name() {
    let stream = ProxyStream::new(1 << 16);
    let mut s = open(&stream);
    stream.push_event(&ev(1)).unwrap();
    stream.record_transport_loss(3);
    stream.record_transport_loss(0);
    stream.push_event(&ev(5)).unwrap();
    let b = s.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.gaps.len(), 1, "zero events record nothing");
    assert_eq!(b.gaps[0].kind, GapKind::Overflow);
    assert_eq!(b.gaps[0].bytes_lost, 0);
    let c = s.coverage();
    assert_eq!(c.dropped_events, 3);
    assert!(!c.complete);
    // The cursor cannot pass the gap until the receipt names it.
    let mut unnamed = receipt_for(&b);
    unnamed.gaps_acknowledged.clear();
    assert_eq!(s.ack(&unnamed), Err(SourceFault::GapNotAcknowledged));
    s.ack(&receipt_for(&b)).unwrap();
    assert!(!s.coverage().complete, "complete never comes back");
}
