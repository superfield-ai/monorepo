//! The sink process: `ccsd-audit-sink --dir DIR --socket PATH`.
//! It owns DIR (0700) and serves the write-once local sink on a 0600 socket.
//! It holds no key. Two accounts are better than one and are not required.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use ccsd_audit::sink::{LocalSink, SinkServer};

fn main() {
    let mut dir = None;
    let mut socket = None;
    let mut a = std::env::args().skip(1);
    while let Some(f) = a.next() {
        match f.as_str() {
            "--dir" => dir = a.next().map(PathBuf::from),
            "--socket" => socket = a.next().map(PathBuf::from),
            _ => {}
        }
    }
    let (Some(dir), Some(socket)) = (dir, socket) else {
        eprintln!("usage: ccsd-audit-sink --dir DIR --socket PATH");
        std::process::exit(2);
    };
    let sink = LocalSink::open(&dir).expect("sink directory");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    println!("ready");
    let _ = SinkServer::new(sink).serve(&listener);
}
