//! Review finding R2 and C4 (AI agent security review, 11 December 2026,
//! `ccsd/docs/code-reviews/2026-12-11-m5-ai-agent-security-review.md`): the
//! sink answered a stream's sequences as one list, and a `RemoteSink` refuses a
//! reply over 1 MiB. Past 131,072 records the list was `TooLarge`, so the
//! shipper's history pass, the verifier's freeze pass and the checkpoint
//! service failed on every pass. A sink peer could force it with small
//! appends. A `RemoteSink` call also had no deadline, so a stalled sink held
//! the checkpoint service's lock.
//!
//! The sink now answers a bounded span (the run from 1 and the highest) or a
//! page from a start value. Each test stream here holds 131,073 objects, one
//! past a whole list's bound, written straight into a `LocalSink` directory and
//! served over its socket. The defeat run turns the whole-list call back on and
//! shows the same calls fail with `TooLarge`.
//!
//! Tier: local, one UID, one host.

mod common;
use common::{record, scratch, SEED};

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ccsd_audit::checkpoint_service::{checkpoint_stream, CheckpointService};
use ccsd_audit::shipper::{ShipError, Shipper};
use ccsd_audit::sink::{
    hex, AuditSink, LocalSink, RemoteSink, SinkError, SinkServer, Span, StreamId,
};
use ccsd_audit::verifier::{object_bytes, Refusal, Verifier};
use ccsd_core::audit::{genesis_hash, AuditSigner};
use ccsd_core::checkpoint::{Checkpoint, CheckpointBody, CheckpointSigner, CheckpointStore};
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_protocol::audit_wire::{AuditBatchWire, AuditEpochWire, AuditRecordWire};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

/// One past the 131,072 sequences a 1 MiB whole-list reply holds.
const N: u64 = 131_073;
const STORE: [u8; 16] = [7; 16];
const CKPT_SEED: [u8; 32] = [3; 32];

fn sid(incarnation: u64, epoch: u64) -> StreamId {
    StreamId {
        store_id: STORE,
        incarnation,
        epoch,
    }
}

/// Writes small objects at `seqs` straight into the sink's directory for `s`,
/// in the layout `LocalSink` uses, without a fsync each.
fn write_objects(sink_root: &Path, s: StreamId, seqs: impl Iterator<Item = (u64, Vec<u8>)>) {
    let dir = sink_root.join(format!(
        "{}-{:020}-{:020}",
        hex(&s.store_id),
        s.incarnation,
        s.epoch
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (seq, bytes) in seqs {
        std::fs::write(dir.join(format!("{seq:020}.rec")), bytes).unwrap();
    }
}

fn ckpt_body(counter: u64) -> CheckpointBody {
    CheckpointBody {
        store_id: STORE,
        incarnation: 1,
        vault_counter: counter,
        manifest_hash: [counter as u8; 32],
        policy_hash: [1; 32],
        roster_hash: [0; 32],
        audit_seq: counter,
        audit_head: [9; 32],
    }
}

/// A served sink holding:
/// - incarnation 1, epoch 1: objects 1 to N (an old stream; history to ship),
/// - incarnation 2, epoch 1: objects 2 to N + 1 (a gap at 1),
/// - incarnation 2, epoch 2: one record signed under `audit_key`, so the
///   verifier counts incarnation 2 as authentic and incarnation 1 as old,
/// - the checkpoint stream: a signed chain of N checkpoints, and its head.
struct Fixture {
    root: PathBuf,
    sink_sock: PathBuf,
    core_sock: PathBuf,
    /// The `after` of each history pull the fake core was asked for.
    pulls: Arc<std::sync::Mutex<Vec<u64>>>,
    /// The key the incarnation 2, epoch 2 record is signed under.
    audit_key: [u8; 65],
}

/// The streams hold 1.6 GB of small files. A stream directory is 0500 after
/// an append, so each is opened again before the tree is removed, on a
/// failure too.
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(dirs) = std::fs::read_dir(self.root.join("sink")) {
            for d in dirs.flatten() {
                let _ = std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700));
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fixture() -> Fixture {
    let root = scratch("sink-paging");
    let sink_root = root.join("sink");
    drop(LocalSink::open(&sink_root).unwrap());
    let small = |seq: u64| seq.to_le_bytes().to_vec();
    write_objects(&sink_root, sid(1, 1), (1..=N).map(|n| (n, small(n))));
    write_objects(&sink_root, sid(2, 1), (2..=N + 1).map(|n| (n, small(n))));
    // The verifier counts a newer incarnation only from an authentic record 1
    // (ccsd-review-verifier-newer-incarnation-from-authenticated-source).
    // Without one, incarnation 1 is not old and its span is never read.
    let audit = AuditSigner::generate().unwrap();
    let newer = sid(2, 2);
    let genesis = genesis_hash(&STORE, newer.incarnation, newer.epoch, &[0; 32]);
    let signed = audit.sign(&record(newer, 1, genesis));
    write_objects(
        &sink_root,
        newer,
        std::iter::once((1, object_bytes(&signed))),
    );

    let signer = CheckpointSigner::from_seed(&CKPT_SEED).unwrap();
    let mut prev = [0u8; 32];
    let mut objs = Vec::with_capacity(N as usize);
    for seq in 1..=N {
        let s = signer.sign(&Checkpoint {
            seq,
            prev,
            body: ckpt_body(seq),
        });
        prev = s.hash();
        objs.push((seq, s.object()));
    }
    write_objects(&sink_root, checkpoint_stream(STORE), objs.into_iter());
    let head_dir = root.join("head");
    std::fs::create_dir_all(&head_dir).unwrap();
    std::fs::set_permissions(&head_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        head_dir.join(format!("checkpoint.head.{}", hex(&STORE))),
        format!("{N} {}\n", hex(&prev)),
    )
    .unwrap();

    let sink_sock = root.join("sink.sock");
    let listener = UnixListener::bind(&sink_sock).unwrap();
    let sink = LocalSink::open(&sink_root).unwrap();
    std::thread::spawn(move || {
        let _ = SinkServer::new(sink).serve(&listener);
    });

    let core_sock = root.join("core.sock");
    let pulls = Arc::new(std::sync::Mutex::new(Vec::new()));
    fake_core(&core_sock, pulls.clone());
    Fixture {
        root,
        sink_sock,
        core_sock,
        pulls,
        audit_key: audit.public_key(),
    }
}

/// Answers the shipper as core would for incarnation 1 in epoch 2: no new
/// records, and epoch 1 holds N + 1 records, the last of them not yet in the
/// sink.
fn fake_core(socket: &Path, pulls: Arc<std::sync::Mutex<Vec<u64>>>) {
    let listener = UnixListener::bind(socket).unwrap();
    let signer = AuditSigner::generate().unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { return };
            let Ok(f) = read_frame(&mut c) else { continue };
            let batch = |epoch, records| AuditBatchWire {
                store_id: STORE,
                incarnation: 1,
                epoch,
                head: 0,
                acknowledged: 0,
                records,
            };
            let message = match f.message {
                Message::AuditPull { .. } => Message::AuditBatch {
                    batch: batch(2, vec![]),
                },
                Message::AuditEpochsRequest => Message::AuditEpochs {
                    epochs: vec![AuditEpochWire {
                        store_id: STORE,
                        incarnation: 1,
                        epoch: 1,
                        audit_key: [4; 65],
                        prev_head: [0; 32],
                        records: N + 1,
                        head_hash: [0; 32],
                    }],
                },
                Message::AuditHistoryPull {
                    epoch: 1, after, ..
                } => {
                    pulls.lock().unwrap().push(after);
                    let records = if after == N {
                        let s = signer.sign(&record(sid(1, 1), N + 1, [0; 32]));
                        vec![AuditRecordWire {
                            bytes: s.bytes,
                            signature: s.signature,
                        }]
                    } else {
                        vec![]
                    };
                    Message::AuditBatch {
                        batch: batch(1, records),
                    }
                }
                _ => Message::Error(ccsd_protocol::ErrorCode::UnknownMessageType),
            };
            let _ = write_frame(
                &mut c,
                &Frame {
                    request_id: f.request_id,
                    message,
                },
            );
        }
    });
}

/// Counts the objects read through it, so a test sees what a call re-reads.
struct Counting {
    inner: RemoteSink,
    objects: Arc<AtomicUsize>,
}

impl AuditSink for Counting {
    fn append(&self, s: StreamId, seq: u64, b: &[u8]) -> Result<(), SinkError> {
        self.inner.append(s, seq, b)
    }
    fn read(&self, s: StreamId, seq: u64) -> Result<Vec<u8>, SinkError> {
        self.objects.fetch_add(1, Ordering::Relaxed);
        self.inner.read(s, seq)
    }
    fn read_batch(&self, s: StreamId, first: u64, n: usize) -> Result<Vec<Vec<u8>>, SinkError> {
        let r = self.inner.read_batch(s, first, n)?;
        self.objects.fetch_add(r.len(), Ordering::Relaxed);
        Ok(r)
    }
    fn sequences_from(&self, s: StreamId, start: u64, max: usize) -> Result<Vec<u64>, SinkError> {
        self.inner.sequences_from(s, start, max)
    }
    fn span(&self, s: StreamId) -> Result<Span, SinkError> {
        self.inner.span(s)
    }
    fn streams(&self) -> Result<Vec<StreamId>, SinkError> {
        self.inner.streams()
    }
    fn overwrite(&self, s: StreamId, seq: u64, b: &[u8]) -> Result<(), SinkError> {
        self.inner.overwrite(s, seq, b)
    }
    fn truncate(&self, s: StreamId, seq: u64, len: usize) -> Result<(), SinkError> {
        self.inner.truncate(s, seq, len)
    }
    fn delete(&self, s: StreamId, seq: u64) -> Result<(), SinkError> {
        self.inner.delete(s, seq)
    }
}

fn remote(f: &Fixture, whole_list: bool) -> RemoteSink {
    let mut r = RemoteSink::new(&f.sink_sock);
    r.whole_list = whole_list;
    r
}

fn verifier(f: &Fixture, whole_list: bool) -> Verifier {
    Verifier::new(
        Box::new(remote(f, whole_list)),
        f.audit_key,
        [0; 32],
        ReceiptIssuer::from_seed(&SEED, [9; 16]).unwrap(),
    )
}

fn checkpoints(f: &Fixture, sink: Box<dyn AuditSink + Send + Sync>) -> CheckpointService {
    CheckpointService::new(
        sink,
        CheckpointSigner::from_seed(&CKPT_SEED).unwrap(),
        &f.root.join("head"),
    )
    .unwrap()
}

#[test]
fn a_stream_past_one_whole_list_reply_still_ships_verifies_and_checkpoints() {
    let f = fixture();
    let sink = remote(&f, false);
    assert_eq!(
        sink.span(sid(1, 1)),
        Ok(Span {
            contiguous: N,
            highest: N
        })
    );
    assert_eq!(
        sink.span(sid(2, 1)),
        Ok(Span {
            contiguous: 0,
            highest: N + 1
        })
    );
    // Paged, the whole list still reads back.
    assert_eq!(sink.sequences(sid(1, 1)).unwrap().len(), N as usize);

    // Ships: the history pass finds the retained head at N and pulls only
    // N + 1.
    let shipper = Shipper::new(f.core_sock.clone(), Box::new(remote(&f, false)), None);
    let pass = shipper.run_once().expect("the shipper's pass");
    assert_eq!(pass.shipped, 1);
    assert_eq!(*f.pulls.lock().unwrap(), vec![N]);
    assert_eq!(sink.span(sid(1, 1)).unwrap().contiguous, N + 1);

    // Verifies: the freeze pass reads the old stream's height, and a receipt
    // over the gap is a gap, not a sink error.
    let mut v = verifier(&f, false);
    assert_eq!(v.scan(), Ok(vec![]));
    assert_eq!(
        v.request_receipt(sid(2, 1), 1, [0; 32], 5000).map(|_| ()),
        Err(Refusal::Gap { sequence: 1 })
    );

    // Checkpoints: the first read verifies the whole chain once. A publish and
    // a read after it verify only the new tail.
    let objects = Arc::new(AtomicUsize::new(0));
    let svc = checkpoints(
        &f,
        Box::new(Counting {
            inner: remote(&f, false),
            objects: objects.clone(),
        }),
    );
    let t = Instant::now();
    let newest = svc.newest(STORE).unwrap().expect("a checkpoint");
    assert_eq!(newest.checkpoint().unwrap().seq, N);
    eprintln!("first read verified {N} checkpoints in {:?}", t.elapsed());
    assert!(objects.load(Ordering::Relaxed) >= N as usize);
    objects.store(0, Ordering::Relaxed);
    assert_eq!(svc.publish(&ckpt_body(N + 1)), Ok(N + 1));
    let after_publish = objects.swap(0, Ordering::Relaxed);
    assert!(
        after_publish <= 2,
        "publish re-read {after_publish} objects"
    );
    let newest = svc.newest(STORE).unwrap().expect("a checkpoint");
    assert_eq!(newest.checkpoint().unwrap().seq, N + 1);
    let after_read = objects.swap(0, Ordering::Relaxed);
    assert!(after_read <= 2, "a read re-read {after_read} objects");

    // Defeat: the whole-list call, as before the finding. Every caller fails.
    let whole = remote(&f, true);
    assert_eq!(whole.span(sid(1, 1)), Err(SinkError::TooLarge));
    let shipper = Shipper::new(f.core_sock.clone(), Box::new(remote(&f, true)), None);
    assert_eq!(
        shipper.run_once(),
        Err(ShipError::Sink(SinkError::TooLarge))
    );
    let mut v = verifier(&f, true);
    assert_eq!(v.scan(), Err(Refusal::Sink(SinkError::TooLarge)));
    assert_eq!(
        v.request_receipt(sid(2, 1), 1, [0; 32], 5000).map(|_| ()),
        Err(Refusal::Sink(SinkError::TooLarge))
    );
    let svc = checkpoints(&f, Box::new(remote(&f, true)));
    assert_eq!(
        svc.newest(STORE),
        Err(ccsd_core::checkpoint::CheckpointError::Invalid),
        "the whole list is TooLarge, which the service reports as invalid"
    );
}

/// A sink that accepts and never answers, or answers a byte at a time, does
/// not hold a caller past the call's deadline.
#[test]
fn a_remote_sink_call_has_a_deadline() {
    let root = scratch("sink-deadline");
    for trickle in [false, true] {
        let sock = root.join(format!("stall-{trickle}.sock"));
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                let Ok(mut c) = conn else { return };
                if trickle {
                    std::thread::spawn(move || {
                        use std::io::Write;
                        // A reply head claiming a body, then a byte each 100 ms.
                        let mut head = vec![0u8];
                        head.extend_from_slice(&64u32.to_le_bytes());
                        let _ = c.write_all(&head);
                        while c.write_all(&[0]).is_ok() {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    });
                } else {
                    held.push(c);
                }
            }
        });
        let sink = RemoteSink::new(&sock).with_deadline(Duration::from_millis(500));
        let t = Instant::now();
        let r = sink.span(sid(1, 1));
        assert!(
            matches!(r, Err(SinkError::Io(_))),
            "trickle={trickle}: {r:?}"
        );
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "trickle={trickle}: the call took {:?}",
            t.elapsed()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
