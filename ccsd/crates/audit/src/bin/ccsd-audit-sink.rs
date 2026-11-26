//! The sink process: `ccsd-audit-sink --dir DIR --socket PATH`.
//! It owns DIR (0700) and serves the write-once local sink on a 0600 socket.
//! It holds no key. Two accounts are better than one and are not required.

use std::path::PathBuf;

use ccsd_audit::sink::{LocalSink, SinkServer};

fn main() {
    let mut dir = None;
    let mut socket = None;
    #[cfg(feature = "test-sink-fsync-faults")]
    let (mut stall_ms, mut ack_first) = (0u64, false);
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--dir" => dir = a.next().map(PathBuf::from),
            "--socket" => socket = a.next().map(PathBuf::from),
            #[cfg(feature = "test-sink-fsync-faults")]
            "--test-stall-ms" => stall_ms = a.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            #[cfg(feature = "test-sink-fsync-faults")]
            "--test-ack-first" => ack_first = true,
            _ => {}
        }
    }
    let (Some(dir), Some(socket)) = (dir, socket) else {
        eprintln!("usage: ccsd-audit-sink --dir DIR --socket PATH");
        std::process::exit(2);
    };
    #[allow(unused_mut)]
    let mut sink = LocalSink::open(&dir).expect("sink directory");
    #[cfg(feature = "test-sink-fsync-faults")]
    {
        sink.stall_before_durable_ms = stall_ms;
    }
    let _ = std::fs::remove_file(&socket);
    let listener = ccsd_peercred::bind_private(&socket).expect("bind");
    println!("ready");
    #[allow(unused_mut)]
    let mut server = SinkServer::new(sink);
    #[cfg(feature = "test-sink-fsync-faults")]
    {
        server.ack_before_durable = ack_first;
    }
    let _ = server.serve(&listener);
}
