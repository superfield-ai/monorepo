//! Review finding (ccsd-m5-independent-security-review): the sink server read a
//! request with no deadline, so one connection that sent nothing held the only
//! serving thread and every later append waited for ever. Retention then stops
//! and core denies grants after the deny age. One UID, local, advisory.

mod common;
use common::scratch;

use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::Duration;

use ccsd_audit::sink::{AuditSink, LocalSink, RemoteSink, SinkServer, StreamId};

#[test]
fn an_idle_connection_does_not_stop_the_sink_from_serving_the_next_one() {
    let root = scratch("sink-stall");
    let socket = root.join("sink.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let sink = LocalSink::open(&root.join("sink")).unwrap();
    std::thread::spawn(move || {
        let _ = SinkServer::new(sink).serve(&listener);
    });
    // A peer that connects and sends nothing.
    let _idle = UnixStream::connect(&socket).unwrap();
    let (tx, rx) = mpsc::channel();
    let s2 = socket.clone();
    std::thread::spawn(move || {
        let stream = StreamId {
            store_id: [1; 16],
            incarnation: 1,
            epoch: 1,
        };
        let _ = tx.send(RemoteSink::new(&s2).append(stream, 1, b"record"));
    });
    // The server's deadline is 5 s. Without one this never answers.
    let got = rx.recv_timeout(Duration::from_secs(20));
    assert_eq!(got, Ok(Ok(())), "the sink stayed blocked on an idle peer");
}

/// Review of 11 December 2026, finding R3: the deadline covers the whole
/// request. A peer that sends one byte every 2 s would otherwise reset a
/// per-read timeout and hold the only serving thread for minutes.
#[test]
fn a_trickling_connection_does_not_stop_the_sink_from_serving_the_next_one() {
    use std::io::Write;
    let root = scratch("sink-trickle");
    let socket = root.join("sink.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let sink = LocalSink::open(&root.join("sink")).unwrap();
    std::thread::spawn(move || {
        let _ = SinkServer::new(sink).serve(&listener);
    });
    let mut slow = UnixStream::connect(&socket).unwrap();
    std::thread::spawn(move || {
        for _ in 0..30 {
            if slow.write_all(&[0]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
    std::thread::sleep(Duration::from_millis(200));
    let (tx, rx) = mpsc::channel();
    let s2 = socket.clone();
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        let stream = StreamId {
            store_id: [2; 16],
            incarnation: 1,
            epoch: 1,
        };
        let _ = tx.send(RemoteSink::new(&s2).append(stream, 1, b"record"));
    });
    let got = rx.recv_timeout(Duration::from_secs(30));
    assert_eq!(
        got,
        Ok(Ok(())),
        "the sink stayed blocked on a trickling peer"
    );
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "served only after {:?}: the deadline is per read",
        started.elapsed()
    );
}

/// Review of 11 December 2026, finding R5: a batch whose sequences would pass
/// u64::MAX is refused, never wrapped to sequence 0.
#[test]
fn a_batch_that_would_overflow_the_sequence_is_refused() {
    let root = scratch("sink-overflow");
    let sink = LocalSink::open(&root.join("sink")).unwrap();
    let stream = StreamId {
        store_id: [3; 16],
        incarnation: 1,
        epoch: 1,
    };
    let two = vec![b"a".to_vec(), b"b".to_vec()];
    assert_eq!(
        sink.append_batch(stream, u64::MAX, &two),
        Err(ccsd_audit::sink::SinkError::TooLarge)
    );
    assert!(
        sink.read(stream, 0).is_err(),
        "nothing wrapped to sequence 0"
    );
}
