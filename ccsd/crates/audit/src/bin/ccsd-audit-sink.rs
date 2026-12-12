//! The sink process: `ccsd-audit-sink --dir DIR --socket PATH [--socket-gid GID]`.
//! It owns DIR (0700) and serves the write-once local sink on a 0600 socket.
//! With `--socket-gid` the socket is 0660 to that group, so a shipper and a
//! verifier under accounts of their own may connect (ADR 0038, review finding
//! R4). It holds no key. Two accounts are better than one and are not required.

use std::path::PathBuf;

use ccsd_audit::sink::{LocalSink, SinkServer};

fn main() {
    let mut dir = None;
    let mut socket = None;
    let mut gid: Option<u32> = None;
    #[cfg(feature = "test-sink-fsync-faults")]
    let (mut stall_ms, mut ack_first) = (0u64, false);
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--dir" => dir = a.next().map(PathBuf::from),
            "--socket" => socket = a.next().map(PathBuf::from),
            "--socket-gid" => match a.next().and_then(|v| v.parse().ok()) {
                Some(g) => gid = Some(g),
                None => {
                    eprintln!("--socket-gid needs a GID");
                    std::process::exit(2);
                }
            },
            #[cfg(feature = "test-sink-fsync-faults")]
            "--test-stall-ms" => stall_ms = a.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            #[cfg(feature = "test-sink-fsync-faults")]
            "--test-ack-first" => ack_first = true,
            _ => {}
        }
    }
    let (Some(dir), Some(socket)) = (dir, socket) else {
        eprintln!("usage: ccsd-audit-sink --dir DIR --socket PATH [--socket-gid GID]");
        std::process::exit(2);
    };
    #[allow(unused_mut)]
    let mut sink = LocalSink::open(&dir).expect("sink directory");
    #[cfg(feature = "test-sink-fsync-faults")]
    {
        sink.stall_before_durable_ms = stall_ms;
    }
    // 0600 by default. With --socket-gid the group may connect (mode 0660),
    // set before the socket reaches its path. Only a dead socket at the path
    // is replaced, never a live one or another file (finding I5).
    let listener = ccsd_peercred::bind_private_group(&socket, gid).unwrap_or_else(|e| {
        let group = gid.map_or_else(String::new, |g| format!(" for --socket-gid {g}"));
        eprintln!("bind {}{group}: {e}", socket.display());
        std::process::exit(2);
    });
    println!("ready");
    #[allow(unused_mut)]
    let mut server = SinkServer::new(sink);
    #[cfg(feature = "test-sink-fsync-faults")]
    {
        server.ack_before_durable = ack_first;
    }
    let _ = server.serve(&listener);
}
