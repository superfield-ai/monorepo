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
