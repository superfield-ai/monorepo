//! The sink process: `ccsd-audit-sink --dir DIR --socket PATH [--socket-gid GID]`.
//! It owns DIR (0700) and serves the write-once local sink on a 0600 socket.
//! With `--socket-gid` the socket is 0660 to that group, so a shipper and a
//! verifier under accounts of their own may connect (ADR 0038, review finding
//! R4). It holds no key. Two accounts are better than one and are not required.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::sink::{LocalSink, SinkServer};

/// `ccsd-audit-sink`, under the contract of [`crate::programs`].
pub fn ccsd_audit_sink(args: Vec<OsString>) -> ExitCode {
    let mut dir = None;
    let mut socket = None;
    let mut gid: Option<u32> = None;
    #[cfg(feature = "test-sink-fsync-faults")]
    let (mut stall_ms, mut ack_first) = (0u64, false);
    let mut a = super::utf8(args);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--dir" => dir = a.next().map(PathBuf::from),
            "--socket" => socket = a.next().map(PathBuf::from),
            "--socket-gid" => match a.next().and_then(|v| v.parse().ok()) {
                Some(g) => gid = Some(g),
                None => {
                    eprintln!("--socket-gid needs a GID");
                    return ExitCode::from(2);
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
        return ExitCode::from(2);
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
    let listener = match ccsd_peercred::bind_private_group(&socket, gid) {
        Ok(l) => l,
        Err(e) => {
            let group = gid.map_or_else(String::new, |g| format!(" for --socket-gid {g}"));
            eprintln!("bind {}{group}: {e}", socket.display());
            return ExitCode::from(2);
        }
    };
    println!("ready");
    #[allow(unused_mut)]
    let mut server = SinkServer::new(sink);
    #[cfg(feature = "test-sink-fsync-faults")]
    {
        server.ack_before_durable = ack_first;
    }
    let _ = server.serve(&listener);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    #[test]
    fn no_arguments_return_status_2() {
        let status = super::ccsd_audit_sink(Vec::new());
        assert_eq!(format!("{status:?}"), format!("{:?}", ExitCode::from(2)));
    }
}
