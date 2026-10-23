//! `ctx-capture-streams`: event identities, separate capture and commit
//! positions, idempotent duplicates, late events, restarts, crashes either
//! side of the acknowledgement, saturation and explicit-file delivery
//! (`docs/contextctl/architecture.md` §8.1).

use contextctl::capture::*;
use contextctl::schema::{Identifier, NamespaceId, ProducerId, StreamId};
use contextctl::store::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-capture-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ns() -> NamespaceId {
    NamespaceId::new("ctl").unwrap()
}

fn stream() -> StreamId {
    StreamId::new("task-1").unwrap()
}

fn declaration() -> AdapterDeclaration {
    AdapterDeclaration {
        class: CaptureClass::Durable,
        payload_limit_bytes: 64,
        truncation: Truncation::Refuse,
        max_admission: 100,
    }
}

fn ev(producer: &str, incarnation: u64, sequence: u64, time: u64, payload: &[u8]) -> EventInput {
    EventInput {
        id: EventId {
            producer: ProducerId::new(producer).unwrap(),
            incarnation,
            sequence,
        },
        source_time: time,
        payload: payload.to_vec(),
    }
}

fn accepted(o: Outcome) -> Positions {
    match o {
        Outcome::Accepted(p) => p,
        other => panic!("expected Accepted, got {other:?}"),
    }
}

/// Fail the first time `point` is reached, then behave.
struct FailOnce {
    point: FaultPoint,
    fired: AtomicUsize,
}

impl FaultHook for FailOnce {
    fn at(&self, point: FaultPoint) -> std::io::Result<()> {
        if point == self.point && self.fired.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(std::io::Error::other(format!(
                "injected crash at {point:?}"
            )));
        }
        Ok(())
    }
}

fn store_failing_at(root: &std::path::Path, point: FaultPoint) -> NamespaceStore {
    NamespaceStore::open_with(
        root,
        &ns(),
        Arc::new(FailOnce {
            point,
            fired: AtomicUsize::new(0),
        }),
        Limits::default(),
    )
    .unwrap()
}

/// Commit something unrelated first, so namespace commit positions and
/// stream capture positions cannot be mistaken for each other.
fn unrelated_commits(store: &NamespaceStore, n: usize) {
    for i in 0..n {
        let tx = store.begin().unwrap();
        store
            .commit(
                tx,
                CommitRequest {
                    principal: "someone-else".into(),
                    request_digest: format!("other-{i}"),
                    events: vec![serde_json::json!({"kind": "other", "n": i})],
                    ..CommitRequest::default()
                },
            )
            .unwrap();
    }
}

#[test]
fn capture_and_commit_positions_are_assigned_separately_and_interleaved_producers_keep_their_identities(
) {
    let root = scratch("positions");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    unrelated_commits(&store, 5);
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    let a1 = accepted(s.capture(ev("agent-a", 1, 1, 100, b"a1")).unwrap());
    let b1 = accepted(s.capture(ev("agent-b", 1, 1, 90, b"b1")).unwrap());
    let a2 = accepted(s.capture(ev("agent-a", 1, 2, 101, b"a2")).unwrap());
    assert_eq!(
        (a1.capture_pos, b1.capture_pos, a2.capture_pos),
        (1, 2, 3),
        "capture positions are the stream's own dense order"
    );
    assert!(
        a1.commit_seq > 5 && b1.commit_seq > a1.commit_seq && a2.commit_seq > b1.commit_seq,
        "commit positions are the namespace's: {a1:?} {b1:?} {a2:?}"
    );
    assert_ne!(a1.capture_pos, a1.commit_seq);
    // The same sequence number from another producer, or another incarnation of
    // the same producer, is a different event.
    let a_new_incarnation = accepted(s.capture(ev("agent-a", 2, 1, 200, b"a-again")).unwrap());
    assert_eq!(a_new_incarnation.capture_pos, 4);
    assert_eq!(s.positions(&ev("agent-a", 1, 1, 0, b"").id), Some(a1));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_duplicate_answers_the_original_positions_and_a_conflict_changes_nothing() {
    let root = scratch("duplicates");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    let first = accepted(s.capture(ev("agent-a", 1, 1, 100, b"same bytes")).unwrap());
    let head = store.head_commit_seq();
    // Even with a different source time, it is the same event.
    match s.capture(ev("agent-a", 1, 1, 999, b"same bytes")).unwrap() {
        Outcome::Duplicate(p) => assert_eq!(p, first),
        other => panic!("expected Duplicate, got {other:?}"),
    }
    match s.capture(ev("agent-a", 1, 1, 100, b"DIFFERENT")).unwrap() {
        Outcome::Conflict {
            stored_digest,
            offered_digest,
            ..
        } => assert_ne!(stored_digest, offered_digest),
        other => panic!("expected Conflict, got {other:?}"),
    }
    assert_eq!(store.head_commit_seq(), head, "neither stored anything");
    assert_eq!(s.coverage().accepted, 1);
    let next = accepted(s.capture(ev("agent-a", 1, 2, 101, b"next")).unwrap());
    assert_eq!(
        next.capture_pos, 2,
        "duplicates and conflicts took no position"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_delayed_event_takes_a_later_capture_position_whatever_its_timestamp_and_a_gap_closes_when_it_arrives(
) {
    let root = scratch("delayed");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    accepted(s.capture(ev("agent-a", 1, 1, 100, b"1")).unwrap());
    accepted(s.capture(ev("agent-a", 1, 2, 101, b"2")).unwrap());
    let five = accepted(s.capture(ev("agent-a", 1, 5, 105, b"5")).unwrap());
    let gaps = s.coverage().gaps;
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!((gaps[0].after, gaps[0].before), (2, 5));
    // Sequence 3 arrives late, with the oldest timestamp of all.
    let three = accepted(s.capture(ev("agent-a", 1, 3, 1, b"3")).unwrap());
    assert!(three.capture_pos > five.capture_pos);
    assert!(three.commit_seq > five.commit_seq);
    let gaps = s.coverage().gaps;
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(
        (gaps[0].after, gaps[0].before),
        (3, 5),
        "the hole shrank to 4"
    );
    accepted(s.capture(ev("agent-a", 1, 4, 2, b"4")).unwrap());
    assert!(s.coverage().gaps.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_restart_restores_every_position_and_identity_and_duplicates_still_answer_the_original() {
    let root = scratch("restart");
    let mut expected = Vec::new();
    {
        let store = NamespaceStore::open(&root, &ns()).unwrap();
        let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
        for n in 1..=7u64 {
            let producer = if n % 2 == 0 { "agent-a" } else { "agent-b" };
            let input = ev(producer, 1, n, 50 - n, format!("payload {n}").as_bytes());
            let id = input.id.clone();
            expected.push((id, accepted(s.capture(input).unwrap())));
        }
    }
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    for (id, positions) in &expected {
        assert_eq!(s.positions(id), Some(*positions));
    }
    let again = ev("agent-b", 1, 3, 0, b"payload 3");
    match s.capture(again).unwrap() {
        Outcome::Duplicate(p) => assert_eq!(p, expected[2].1),
        other => panic!("{other:?}"),
    }
    let next = accepted(s.capture(ev("agent-a", 1, 8, 1, b"payload 8")).unwrap());
    assert_eq!(next.capture_pos, 8);
    assert!(s.coverage().recovered.is_empty() && s.coverage().lost.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_crash_before_the_commit_is_durable_is_listed_as_lost_and_the_producer_can_offer_it_again() {
    let root = scratch("crash-before");
    let store = store_failing_at(&root, FaultPoint::BeforeJournalAppend);
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    let err = s.capture(ev("agent-a", 1, 1, 1, b"one")).unwrap_err();
    assert!(err.to_string().contains("injected crash"), "{err}");
    // The stream refuses further use until reopened.
    assert!(matches!(
        s.capture(ev("agent-a", 1, 2, 2, b"two")),
        Err(CaptureError::NeedsReopen)
    ));
    drop(s);
    drop(store);

    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    let cov = s.coverage();
    assert_eq!(cov.lost.len(), 1, "{cov:?}");
    assert!(cov.recovered.is_empty());
    assert_eq!(
        s.positions(&cov.lost[0]),
        None,
        "a lost event was never acknowledged"
    );
    // The producer retries: accepted, at a later position than the lost one.
    let retry = accepted(s.capture(ev("agent-a", 1, 1, 1, b"one")).unwrap());
    assert_eq!(retry.capture_pos, 2);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_crash_after_the_commit_is_durable_but_before_the_acknowledgement_is_recovered_exactly_once() {
    let root = scratch("crash-after");
    let id = {
        let store = store_failing_at(&root, FaultPoint::BeforeAck);
        let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
        let input = ev("agent-a", 1, 1, 1, b"durable");
        let id = input.id.clone();
        assert!(s.capture(input).is_err(), "the acknowledgement was lost");
        id
    };
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let commits_before_open = store.head_commit_seq();
    let mut s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    let cov = s.coverage();
    assert_eq!(cov.recovered, vec![id.clone()], "{cov:?}");
    assert!(cov.lost.is_empty());
    let positions = s.positions(&id).expect("recovered events hold positions");
    assert_eq!(positions.capture_pos, 1);
    assert_eq!(
        positions.commit_seq, commits_before_open,
        "the commit that already happened is the event's commit position"
    );
    assert_eq!(
        store.head_commit_seq(),
        commits_before_open,
        "recovery wrote no second commit"
    );
    match s.capture(ev("agent-a", 1, 1, 1, b"durable")).unwrap() {
        Outcome::Duplicate(p) => assert_eq!(p, positions),
        other => panic!("{other:?}"),
    }
    // And a second restart is quiet: it was acknowledged on the first.
    drop(s);
    drop(store);
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let s = CaptureStream::open(&store, stream(), declaration()).unwrap();
    assert!(s.coverage().recovered.is_empty());
    assert_eq!(s.positions(&id), Some(positions));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn admission_beyond_the_declared_capacity_is_backpressured_not_dropped() {
    let root = scratch("backpressure");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let mut decl = declaration();
    decl.max_admission = 3;
    let mut s = CaptureStream::open(&store, stream(), decl).unwrap();
    let batch: Vec<EventInput> = (1..=10u64)
        .map(|n| ev("agent-a", 1, n, n, format!("e{n}").as_bytes()))
        .collect();
    let outcomes = s.capture_batch(batch.clone()).unwrap();
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, Outcome::Accepted(_)))
            .count(),
        3
    );
    let pressed: Vec<u64> = outcomes
        .iter()
        .filter_map(|o| match o {
            Outcome::Backpressured(id) => Some(id.sequence),
            _ => None,
        })
        .collect();
    assert_eq!(pressed, (4..=10).collect::<Vec<_>>());
    assert_eq!(
        s.coverage().accepted,
        3,
        "nothing about a pressed event was kept"
    );
    // Offering the rest later, in admission-sized slices, takes them all.
    let rest: Vec<EventInput> = batch[3..].to_vec();
    for chunk in rest.chunks(3) {
        for o in s.capture_batch(chunk.to_vec()).unwrap() {
            assert!(matches!(o, Outcome::Accepted(_)), "{o:?}");
        }
    }
    assert_eq!(s.coverage().accepted, 10);
    assert!(s.coverage().gaps.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_oversized_payload_is_refused_or_stored_truncated_and_marked_never_silently_cut() {
    let root = scratch("limits");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let big = vec![b'x'; 200];
    let mut refuse = CaptureStream::open(&store, stream(), declaration()).unwrap();
    match refuse.capture(ev("agent-a", 1, 1, 1, &big)).unwrap() {
        Outcome::PayloadTooLarge { bytes, limit, .. } => assert_eq!((bytes, limit), (200, 64)),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        refuse.coverage().accepted,
        0,
        "a refused event takes no position"
    );
    drop(refuse);

    let mut decl = declaration();
    decl.truncation = Truncation::TruncateMarked;
    decl.class = CaptureClass::BoundedLoss;
    let mut s = CaptureStream::open(&store, StreamId::new("task-2").unwrap(), decl).unwrap();
    let p = accepted(s.capture(ev("agent-a", 1, 1, 1, &big)).unwrap());
    let cov = s.coverage();
    assert_eq!(cov.truncated.len(), 1);
    assert_eq!(cov.adapter.class, CaptureClass::BoundedLoss);
    // The same offer again is a duplicate of the truncated event, and a
    // different one is a conflict.
    match s.capture(ev("agent-a", 1, 1, 1, &big)).unwrap() {
        Outcome::Duplicate(q) => assert_eq!(q, p),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        s.capture(ev("agent-a", 1, 1, 1, &[b'y'; 200])).unwrap(),
        Outcome::Conflict { .. }
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_adapter_class_is_declared_in_the_coverage() {
    let root = scratch("classes");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    for (n, class) in [
        CaptureClass::Durable,
        CaptureClass::BoundedLoss,
        CaptureClass::BestEffort,
    ]
    .into_iter()
    .enumerate()
    {
        let mut decl = declaration();
        decl.class = class;
        let s = CaptureStream::open(
            &store,
            StreamId::new(format!("s-{n}")).unwrap(),
            decl.clone(),
        )
        .unwrap();
        assert_eq!(s.coverage().adapter, decl);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_explicit_file_delivery_is_deterministic_and_keeps_source_digests_and_omissions() {
    let root = scratch("delivery");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let mut decl = declaration();
    decl.truncation = Truncation::TruncateMarked;
    let mut s = CaptureStream::open(&store, stream(), decl).unwrap();
    accepted(s.capture(ev("agent-a", 1, 1, 1, b"small")).unwrap());
    let big = vec![b'z'; 150];
    accepted(s.capture(ev("agent-a", 1, 2, 2, &big)).unwrap());
    accepted(s.capture(ev("agent-b", 1, 1, 3, b"other")).unwrap());

    let one = root.join("one.jsonl");
    let two = root.join("two.jsonl");
    let m1 = s.deliver_to_file(1, 3, &one).unwrap();
    let m2 = s.deliver_to_file(1, 3, &two).unwrap();
    assert_eq!(std::fs::read(&one).unwrap(), std::fs::read(&two).unwrap());
    assert_eq!(m1, m2);
    assert_eq!(m1.events.len(), 3);
    assert!(m1.omitted.is_empty());
    let truncated = &m1.events[1];
    assert!(truncated.truncated);
    assert_ne!(truncated.source_digest, truncated.payload_digest);
    assert_eq!(
        truncated.source_digest,
        contextctl::capture::source_digest(&big),
        "the delivery keeps the digest of what the producer offered"
    );
    // A range is honoured, in capture order.
    let part = s.deliver_to_file(2, 3, &root.join("part.jsonl")).unwrap();
    assert_eq!(part.events.len(), 2);
    assert_eq!(part.events[0].capture_pos, 2);

    // Remove one payload artifact behind the stream's back: the delivery says
    // it left that event out, and why.
    let victim = m1.events[0].payload_digest.clone();
    let artifacts = store.root().join("artifacts");
    let mut removed = false;
    for entry in walk(&artifacts) {
        if entry
            .to_string_lossy()
            .contains(victim.trim_start_matches("sha256:"))
        {
            std::fs::remove_file(&entry).unwrap();
            removed = true;
        }
    }
    assert!(removed, "found the artifact for {victim}");
    let after = s.deliver_to_file(1, 3, &root.join("after.jsonl")).unwrap();
    assert_eq!(after.events.len(), 2);
    assert_eq!(after.omitted.len(), 1);
    assert_eq!(after.omitted[0].capture_pos, 1);
    let _ = std::fs::remove_dir_all(&root);
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}
