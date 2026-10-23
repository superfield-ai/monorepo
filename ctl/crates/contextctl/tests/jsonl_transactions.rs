//! `ctx-jsonl-transactions`: the namespace JSONL store publishes atomically,
//! recovers exactly what was committed, rotates behind synchronised
//! snapshots, and refuses expired idempotency keys instead of repeating
//! effects (`docs/contextctl/architecture.md` §4).

use contextctl::schema::{Digest, Identifier, NamespaceId};
use contextctl::store::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-store-{name}-{}-{}",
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

/// Fail (as an I/O error) the first time `point` is reached, then behave.
struct FailOnce {
    point: FaultPoint,
    fired: AtomicUsize,
}

impl FailOnce {
    fn new(point: FaultPoint) -> Arc<Self> {
        Arc::new(FailOnce {
            point,
            fired: AtomicUsize::new(0),
        })
    }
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

fn record_path(id: &str, rev: &str) -> ObjectPath {
    ObjectPath::revision("records", id, rev).unwrap()
}

fn request(
    principal: &str,
    key: Option<(u64, &str)>,
    digest: &str,
    result: serde_json::Value,
) -> CommitRequest {
    CommitRequest {
        principal: principal.into(),
        idempotency: key.map(|(epoch, key)| IdempotencyKey {
            epoch,
            key: key.into(),
        }),
        request_digest: digest.into(),
        result,
        ..CommitRequest::default()
    }
}

/// Stage one revision of record `id` and commit it, expecting head `from`.
fn publish(
    store: &NamespaceStore,
    id: &str,
    rev: &str,
    from: Option<&str>,
    bytes: &[u8],
    key: Option<(u64, &str)>,
) -> StoreResult<CommitAck> {
    let mut tx = store.begin()?;
    store.stage_object(&mut tx, record_path(id, rev), bytes)?;
    let mut req = request(
        "tester",
        key,
        &format!("req-{id}-{rev}"),
        json!({"published": rev}),
    );
    req.expected_heads
        .insert(format!("records/{id}"), from.map(str::to_string));
    store.commit(tx, req)
}

fn journal_files(root: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(root.join("ctl/events/commits"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

#[test]
fn a_commit_is_visible_only_after_its_journal_record_and_staging_is_never_knowledge() {
    let root = scratch("visible");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let path = record_path("doc", "r1");
    let mut tx = store.begin().unwrap();
    let digest = store
        .stage_object(&mut tx, path.clone(), b"{\"v\":1}")
        .unwrap();
    assert_eq!(digest, Digest::of(b"{\"v\":1}"));
    // Staged, not committed: no head, no object, nothing readable as knowledge.
    assert_eq!(store.head("records/doc"), None);
    assert_eq!(store.read_object(&path).unwrap(), None);
    assert!(root.join("ctl/staging").join(tx.id()).exists());

    let ack = store
        .commit(tx, request("tester", None, "req-1", json!({"ok": true})))
        .unwrap();
    assert_eq!(ack.commit_seq, 1);
    assert!(!ack.replayed);
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));
    assert_eq!(
        store.read_object(&path).unwrap().as_deref(),
        Some(&b"{\"v\":1}"[..])
    );
    assert!(
        std::fs::read_dir(root.join("ctl/staging"))
            .unwrap()
            .next()
            .is_none(),
        "staging is gone"
    );
    let heads = std::fs::read_to_string(root.join("ctl/derived/heads.jsonl")).unwrap();
    assert!(heads.contains("records/doc"), "{heads}");
    // The object lives at the §4 semantic path, immutable.
    assert!(root.join("ctl/records/doc/revisions/r1.jsonl").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn object_paths_are_validated_never_user_supplied_traversal() {
    assert!(ObjectPath::revision("records", "../etc", "r1").is_err());
    assert!(ObjectPath::revision("records", "doc", "a/b").is_err());
    assert!(
        ObjectPath::revision("secrets", "doc", "r1").is_err(),
        "unknown kind"
    );
    assert!(ObjectPath::parse("records/doc/revisions/r1.jsonl").is_ok());
    assert!(ObjectPath::parse("records/doc/r1.jsonl").is_err());
    assert_eq!(record_path("doc", "r1").head_key(), "records/doc");
}

#[test]
fn an_expected_head_mismatch_and_a_changed_payload_key_reuse_are_refused() {
    let root = scratch("preconditions");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let epoch = store.issue_epoch();
    publish(&store, "doc", "r1", None, b"one", Some((epoch, "k1"))).unwrap();
    // Same base, two writers: the second sees the head it did not expect.
    let err = publish(&store, "doc", "r2", None, b"two", None).unwrap_err();
    assert!(
        matches!(err, StoreError::ExpectedHeadMismatch { .. }),
        "{err}"
    );
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));
    assert_eq!(
        store.read_object(&record_path("doc", "r2")).unwrap(),
        None,
        "a refused write publishes nothing"
    );
    // Exact replay: same key, same request digest, saved result, nothing re-run.
    let again = publish(&store, "doc", "r1", None, b"one", Some((epoch, "k1"))).unwrap();
    assert!(again.replayed);
    assert_eq!(again.commit_seq, 1);
    assert_eq!(again.result, json!({"published": "r1"}));
    assert_eq!(store.head_commit_seq(), 1, "a replay appends nothing");
    // Same key, different request: conflict.
    let err = publish(&store, "other", "r1", None, b"x", Some((epoch, "k1"))).unwrap_err();
    assert!(
        matches!(err, StoreError::IdempotencyConflict { .. }),
        "{err}"
    );
    // An existing object under the same identity is never replaced.
    let ok = publish(&store, "doc", "r2", Some("r1"), b"two", None).unwrap();
    assert_eq!(ok.commit_seq, 2);
    let mut tx = store.begin().unwrap();
    store
        .stage_object(&mut tx, record_path("doc", "r2"), b"different")
        .unwrap();
    let err = store
        .commit(tx, request("tester", None, "req-x", json!({})))
        .unwrap_err();
    assert!(matches!(err, StoreError::ObjectExists { .. }), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_crash_at_every_boundary_leaves_old_or_new_visible_never_a_mix() {
    for point in [
        FaultPoint::AfterStageWrite,
        FaultPoint::AfterObjectFinalize,
        FaultPoint::BeforeJournalAppend,
        FaultPoint::AfterJournalSync,
        FaultPoint::BeforeInstallHeads,
        FaultPoint::BeforeAck,
    ] {
        let root = scratch(&format!("crash-{point:?}"));
        {
            let store = NamespaceStore::open(&root, &ns()).unwrap();
            publish(&store, "doc", "r1", None, b"one", None).unwrap();
        }
        let faults = FailOnce::new(point);
        let outcome = {
            let store =
                NamespaceStore::open_with(&root, &ns(), faults.clone(), Limits::default()).unwrap();
            publish(&store, "doc", "r2", Some("r1"), b"two", None)
        };
        let committed_before_crash = matches!(
            point,
            FaultPoint::AfterJournalSync | FaultPoint::BeforeInstallHeads | FaultPoint::BeforeAck
        );
        assert!(
            outcome.is_err(),
            "{point:?}: the injected crash must surface"
        );
        // Restart: whatever the journal says is what is visible.
        let store = NamespaceStore::open(&root, &ns()).unwrap();
        let head = store.head("records/doc");
        if committed_before_crash {
            assert_eq!(
                head.as_deref(),
                Some("r2"),
                "{point:?}: the journal was synced, so r2 is committed"
            );
            assert_eq!(
                store
                    .read_object(&record_path("doc", "r2"))
                    .unwrap()
                    .as_deref(),
                Some(&b"two"[..])
            );
            assert_eq!(store.head_commit_seq(), 2);
        } else {
            assert_eq!(
                head.as_deref(),
                Some("r1"),
                "{point:?}: nothing after the old head is visible"
            );
            assert_eq!(
                store.read_object(&record_path("doc", "r2")).unwrap(),
                None,
                "{point:?}"
            );
            assert_eq!(store.head_commit_seq(), 1);
        }
        assert!(
            std::fs::read_dir(root.join("ctl/staging"))
                .unwrap()
                .next()
                .is_none(),
            "{point:?}: uncommitted staging is discarded on restart"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn a_crash_after_the_journal_sync_but_before_the_reply_replays_the_saved_result_on_retry() {
    let root = scratch("retry-after-sync");
    let faults = FailOnce::new(FaultPoint::BeforeAck);
    let epoch = {
        let store = NamespaceStore::open_with(&root, &ns(), faults, Limits::default()).unwrap();
        let epoch = store.issue_epoch();
        let err = publish(&store, "doc", "r1", None, b"one", Some((epoch, "k"))).unwrap_err();
        assert!(matches!(err, StoreError::Io(_)), "{err}");
        epoch
    };
    // The epoch was issued in memory only; a restart re-learns it from the
    // snapshot or re-issues it. Re-issue, then retry under the key.
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let saved = store
        .idempotency_result(&IdempotencyKey {
            epoch,
            key: "k".into(),
        })
        .expect("the result was committed with the record");
    assert_eq!(saved.result, json!({"published": "r1"}));
    while store.current_epoch() < epoch {
        store.issue_epoch();
    }
    let ack = publish(&store, "doc", "r1", None, b"one", Some((epoch, "k"))).unwrap();
    assert!(ack.replayed, "the retry gets the saved result");
    assert_eq!(ack.commit_seq, 1);
    assert_eq!(store.head_commit_seq(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recovery_trims_only_an_incomplete_tail_and_refuses_interior_corruption_bad_digests_and_missing_objects(
) {
    // An incomplete trailing line is a crash's tail: trimmed, the rest kept.
    let root = scratch("tail");
    {
        let store = NamespaceStore::open(&root, &ns()).unwrap();
        publish(&store, "doc", "r1", None, b"one", None).unwrap();
        publish(&store, "doc", "r2", Some("r1"), b"two", None).unwrap();
    }
    let segment = journal_files(&root).pop().unwrap();
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes.extend_from_slice(b"{\"record\":{\"commit_seq\":3,\"tru");
    std::fs::write(&segment, &bytes).unwrap();
    {
        let store = NamespaceStore::open(&root, &ns()).unwrap();
        assert_eq!(store.head("records/doc").as_deref(), Some("r2"));
        assert_eq!(store.head_commit_seq(), 2);
        let after = std::fs::read(&segment).unwrap();
        assert!(
            after.ends_with(b"}\n"),
            "the tail was cut at the last complete line"
        );
        assert!(!after.windows(4).any(|w| w == b"\"tru"));
    }

    // A complete record with a bad digest is refused, not treated as a tail.
    let text = std::fs::read_to_string(&segment).unwrap();
    // The line-level digest is the last `"digest":"` on the first line; the
    // record's own object digests come earlier and are not the target.
    let (first, rest) = text.split_once('\n').unwrap();
    let cut = first.rfind("\"digest\":\"").unwrap() + "\"digest\":\"".len();
    let mut flipped = first.to_string();
    flipped.replace_range(
        cut..cut + 1,
        if &first[cut..cut + 1] == "0" {
            "1"
        } else {
            "0"
        },
    );
    std::fs::write(&segment, format!("{flipped}\n{rest}")).unwrap();
    let err = NamespaceStore::open(&root, &ns())
        .err()
        .expect("a digest-invalid record refuses");
    assert!(matches!(err, StoreError::Corrupt(_)), "{err}");
    std::fs::write(&segment, &text).unwrap();

    // Interior corruption (a damaged first line with a complete second one).
    let mut lines: Vec<&str> = text.lines().collect();
    let damaged = lines[0].replacen("\"commit_seq\":1", "\"commit_seq\":7", 1);
    lines[0] = &damaged;
    std::fs::write(&segment, format!("{}\n", lines.join("\n"))).unwrap();
    let err = NamespaceStore::open(&root, &ns())
        .err()
        .expect("interior corruption refuses");
    assert!(matches!(err, StoreError::Corrupt(_)), "{err}");
    std::fs::write(&segment, &text).unwrap();

    // A committed object that is missing or changed refuses.
    std::fs::write(root.join("ctl/records/doc/revisions/r2.jsonl"), b"tampered").unwrap();
    let err = NamespaceStore::open(&root, &ns())
        .err()
        .expect("a missing committed object refuses");
    assert!(
        matches!(err, StoreError::MissingObject { commit_seq: 2, .. }),
        "{err}"
    );
    std::fs::write(root.join("ctl/records/doc/revisions/r2.jsonl"), b"two").unwrap();
    assert!(
        NamespaceStore::open(&root, &ns()).is_ok(),
        "restored bytes recover"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_second_writer_on_the_same_namespace_is_refused() {
    let root = scratch("lock");
    let first = NamespaceStore::open(&root, &ns()).unwrap();
    let err = NamespaceStore::open(&root, &ns())
        .err()
        .expect("one exclusive writer");
    assert!(matches!(err, StoreError::Locked(_)), "{err}");
    drop(first);
    assert!(NamespaceStore::open(&root, &ns()).is_ok());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rotation_snapshots_before_retiring_segments_and_preserves_positions_pins_and_pending_work() {
    let root = scratch("rotate");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let epoch = store.issue_epoch();
    publish(&store, "a", "r1", None, b"a1", Some((epoch, "ka"))).unwrap();
    // Accepted work: an outbox intent pinned to this epoch.
    let mut tx = store.begin().unwrap();
    store
        .stage_object(&mut tx, record_path("b", "r1"), b"b1")
        .unwrap();
    let mut req = request(
        "tester",
        Some((epoch, "kb")),
        "req-b",
        json!({"published": "r1"}),
    );
    req.outbox.push(OutboxIntent {
        intent_id: "notify-b".into(),
        payload: json!({"commit_seq": 2}),
        epoch: None,
    });
    store.commit(tx, req).unwrap();
    assert_eq!(store.pending_outbox().len(), 1);
    let pin = store.pin_read("reader-1");
    assert_eq!(pin.commit_seq, 2);

    let snapshot = store.rotate().unwrap();
    assert!(snapshot.exists());
    publish(&store, "a", "r2", Some("r1"), b"a2", None).unwrap();
    assert_eq!(
        store.head_commit_seq(),
        3,
        "sequence numbers continue across rotation"
    );
    assert_eq!(
        journal_files(&root).len(),
        2,
        "a new segment after rotation"
    );

    // The pin and the pending intent both hold the first segment.
    assert!(store.retire_segments().unwrap().is_empty());
    store.release_pin(&pin);
    assert!(
        store.retire_segments().unwrap().is_empty(),
        "pending work still pins it"
    );
    // Complete the intent in a commit; now the segment may go.
    let mut tx = store.begin().unwrap();
    store
        .stage_object(&mut tx, record_path("b", "r2"), b"b2")
        .unwrap();
    let mut req = request("tester", None, "req-b2", json!({}));
    req.completed_intents.push("notify-b".into());
    store.commit(tx, req).unwrap();
    assert!(store.pending_outbox().is_empty());
    let removed = store.retire_segments().unwrap();
    assert_eq!(removed.len(), 1, "{removed:?}");
    let window = store.replay_window();
    assert_eq!(window.head_commit_seq, 4);
    assert_eq!(
        window.oldest_commit_seq, 3,
        "replay starts where the retained journal starts"
    );

    // Everything recovers from snapshot plus the remaining segment: heads,
    // idempotency results, the epoch, and the retired segment's commits.
    drop(store);
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    assert_eq!(store.head("records/a").as_deref(), Some("r2"));
    assert_eq!(store.head("records/b").as_deref(), Some("r2"));
    assert_eq!(store.head_commit_seq(), 4);
    assert_eq!(store.current_epoch(), epoch);
    assert!(store
        .idempotency_result(&IdempotencyKey {
            epoch,
            key: "ka".into()
        })
        .is_some());
    assert_eq!(
        store
            .read_object(&record_path("a", "r1"))
            .unwrap()
            .as_deref(),
        Some(&b"a1"[..])
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_crash_through_snapshot_install_or_segment_deletion_recovers_the_same_state() {
    for point in [
        FaultPoint::AfterSnapshotWrite,
        FaultPoint::BeforeSegmentDelete,
    ] {
        let root = scratch(&format!("rotate-crash-{point:?}"));
        let faults = FailOnce::new(point);
        {
            let store = NamespaceStore::open_with(&root, &ns(), faults, Limits::default()).unwrap();
            publish(&store, "a", "r1", None, b"a1", None).unwrap();
            let rotated = store.rotate();
            if point == FaultPoint::AfterSnapshotWrite {
                assert!(rotated.is_err());
            } else {
                rotated.unwrap();
                publish(&store, "a", "r2", Some("r1"), b"a2", None).unwrap();
                assert!(store.retire_segments().is_err());
            }
        }
        let store = NamespaceStore::open(&root, &ns()).unwrap();
        let expected = if point == FaultPoint::AfterSnapshotWrite {
            "r1"
        } else {
            "r2"
        };
        assert_eq!(
            store.head("records/a").as_deref(),
            Some(expected),
            "{point:?}"
        );
        assert!(store.retire_segments().is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn retired_epochs_refuse_their_keys_explicitly_and_pending_work_pins_its_epoch() {
    let root = scratch("epochs");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let e1 = store.issue_epoch();
    publish(&store, "a", "r1", None, b"a1", Some((e1, "k1"))).unwrap();
    let mut tx = store.begin().unwrap();
    store
        .stage_object(&mut tx, record_path("b", "r1"), b"b1")
        .unwrap();
    let mut req = request("tester", Some((e1, "k2")), "req-b", json!({}));
    req.outbox.push(OutboxIntent {
        intent_id: "send-b".into(),
        payload: json!({"commit_seq": 2}),
        epoch: None,
    });
    store.commit(tx, req).unwrap();
    // Pending work under e1 pins it: retirement is refused by name.
    let err = store.retire_epoch(e1, "operator").unwrap_err();
    assert!(
        matches!(err, StoreError::EpochPinned { epoch, .. } if epoch == e1),
        "{err}"
    );
    let mut tx = store.begin().unwrap();
    store
        .stage_object(&mut tx, record_path("b", "r2"), b"b2")
        .unwrap();
    let mut req = request("tester", None, "req-b2", json!({}));
    req.completed_intents.push("send-b".into());
    store.commit(tx, req).unwrap();
    let e2 = store.issue_epoch();
    store.retire_epoch(e1, "operator").unwrap();
    assert!(store.retired_epochs().contains(&e1));
    // A forgotten key under the retired epoch is an explicit expiry, not a
    // repeat and not a replay.
    let err = publish(&store, "a", "r1", None, b"a1", Some((e1, "k1"))).unwrap_err();
    assert!(
        matches!(err, StoreError::ExpiredEpoch { epoch } if epoch == e1),
        "{err}"
    );
    let err = publish(&store, "c", "r1", None, b"c1", Some((e1, "fresh"))).unwrap_err();
    assert!(matches!(err, StoreError::ExpiredEpoch { .. }), "{err}");
    assert_eq!(store.head("records/c"), None, "no effect happened");
    let err = publish(&store, "c", "r1", None, b"c1", Some((e2 + 5, "x"))).unwrap_err();
    assert!(matches!(err, StoreError::UnknownEpoch { .. }), "{err}");
    publish(&store, "c", "r1", None, b"c1", Some((e2, "k3"))).unwrap();
    // The marker survives rotation and restart; the history does not.
    store.rotate().unwrap();
    drop(store);
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    assert!(store.retired_epochs().contains(&e1));
    assert!(store
        .idempotency_result(&IdempotencyKey {
            epoch: e1,
            key: "k1".into()
        })
        .is_none());
    let err = publish(&store, "a", "r9", Some("r1"), b"a9", Some((e1, "k9"))).unwrap_err();
    assert!(matches!(err, StoreError::ExpiredEpoch { .. }), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn artifacts_are_digest_addressed_published_with_the_commit_and_only_committed_bytes_are_readable()
{
    let root = scratch("artifacts");
    let bytes = b"\x00\x01binary\xff".repeat(100);
    let digest = Digest::of(&bytes);
    // Interrupted before the journal: staged artifact bytes are not visible.
    {
        let faults = FailOnce::new(FaultPoint::BeforeJournalAppend);
        let store = NamespaceStore::open_with(&root, &ns(), faults, Limits::default()).unwrap();
        let mut tx = store.begin().unwrap();
        assert_eq!(store.stage_artifact(&mut tx, &bytes).unwrap(), digest);
        assert!(store
            .commit(tx, request("tester", None, "req-art", json!({})))
            .is_err());
    }
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    assert_eq!(
        store.read_artifact(&digest).unwrap(),
        None,
        "finalised but uncommitted bytes are not knowledge"
    );
    // Committed: readable by digest, verified.
    let mut tx = store.begin().unwrap();
    store.stage_artifact(&mut tx, &bytes).unwrap();
    let ack = store
        .commit(tx, request("tester", None, "req-art-2", json!({})))
        .unwrap();
    assert_eq!(ack.commit_seq, 1);
    assert_eq!(
        store.read_artifact(&digest).unwrap().as_deref(),
        Some(&bytes[..])
    );
    // A summary or a changed file never stands in for the bytes.
    std::fs::write(
        root.join("ctl/artifacts").join(digest.as_str()),
        b"a narrative summary",
    )
    .unwrap();
    let err = store.read_artifact(&digest).unwrap_err();
    assert!(matches!(err, StoreError::Corrupt(_)), "{err}");
    drop(store);
    let err = NamespaceStore::open(&root, &ns())
        .err()
        .expect("a committed artifact that changed refuses recovery");
    assert!(matches!(err, StoreError::MissingObject { .. }), "{err}");
    // Limits are enforced before anything is staged.
    std::fs::write(root.join("ctl/artifacts").join(digest.as_str()), &bytes).unwrap();
    let small = NamespaceStore::open_with(
        &root,
        &ns(),
        Arc::new(NoFaults),
        Limits {
            max_object_bytes: 4,
            max_artifact_bytes: 8,
        },
    )
    .unwrap();
    let mut tx = small.begin().unwrap();
    assert!(matches!(
        small.stage_artifact(&mut tx, &bytes),
        Err(StoreError::TooLarge { .. })
    ));
    assert!(matches!(
        small.stage_object(&mut tx, record_path("d", "r1"), b"12345"),
        Err(StoreError::TooLarge { .. })
    ));
    small.abort(tx);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn concurrent_same_base_writers_commit_exactly_one_and_the_loser_sees_the_head_it_missed() {
    let root = scratch("race");
    let store = Arc::new(NamespaceStore::open(&root, &ns()).unwrap());
    publish(&store, "doc", "r0", None, b"base", None).unwrap();
    let results = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for i in 0..6 {
        let store = Arc::clone(&store);
        let results = Arc::clone(&results);
        handles.push(std::thread::spawn(move || {
            let rev = format!("r{}", i + 1);
            let out = publish(&store, "doc", &rev, Some("r0"), rev.as_bytes(), None);
            results.lock().unwrap().push(out);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let results = results.lock().unwrap();
    let wins = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(wins, 1, "exactly one same-base writer lands: {results:?}");
    assert!(results
        .iter()
        .filter(|r| r.is_err())
        .all(|r| matches!(r, Err(StoreError::ExpectedHeadMismatch { .. }))));
    assert_eq!(store.head_commit_seq(), 2);
    // No acknowledged commit names a payload that is missing.
    let head = store.head("records/doc").unwrap();
    assert!(store
        .read_object(&record_path("doc", &head))
        .unwrap()
        .is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_commit_record_carries_the_facts_section_4_names_and_no_payload() {
    let root = scratch("record-shape");
    let store = NamespaceStore::open(&root, &ns()).unwrap();
    let epoch = store.issue_epoch();
    let mut tx = store.begin().unwrap();
    store
        .stage_object(&mut tx, record_path("doc", "r1"), b"SECRET PAYLOAD BYTES")
        .unwrap();
    let mut req = request("alice", Some((epoch, "k")), "reqdigest", json!({"ok": 1}));
    req.events.push(json!({"kind": "record-published"}));
    req.purge_markers.push("purge-old".into());
    store.commit(tx, req).unwrap();
    let text = std::fs::read_to_string(journal_files(&root).pop().unwrap()).unwrap();
    let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let record = &line["record"];
    for field in [
        "commit_seq",
        "transaction_id",
        "principal",
        "idempotency",
        "request_digest",
        "objects",
        "heads",
        "events",
        "purge_markers",
        "result",
        "prev",
    ] {
        assert!(record.get(field).is_some(), "missing {field}: {record}");
    }
    assert!(line.get("len").is_some() && line.get("digest").is_some());
    assert!(
        !text.contains("SECRET PAYLOAD BYTES"),
        "the journal carries references, never payloads"
    );
    assert_eq!(record["principal"], "alice");
    assert_eq!(
        record["objects"][0]["digest"],
        Digest::of(b"SECRET PAYLOAD BYTES").as_str()
    );
    let _: BTreeMap<String, String> = store.heads();
    let _ = std::fs::remove_dir_all(&root);
}
