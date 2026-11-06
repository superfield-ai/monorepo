// fastenv-line-client — a second principal's own process for the Native conformance cases
// (feature `fastenv-native-service-case-bodies-identity`).
//
// Canonical docs: "Conformance suite, as implemented" in crates/fastenv/docs/service-seam.md.
//
// The version 1 gate pins every request line to the process that sent it (SCM_CREDENTIALS), so a
// second enrolled principal must send from a process of its own. The Native harness starts this
// program through `ThrowawayServer::spawn_enrolled`, which enrolls this pid and writes its token.
//
//   fastenv-line-client SOCKET REQUESTS
//
// REQUESTS is a FIFO the harness writes. Each line read from it is sent exactly as read on a fresh
// connection to SOCKET, which is closed after its first reply line (a stream open returns its opening
// reply), and that reply line is written to stdout. The harness puts the token in the line, so this
// program decides nothing: it is only the sending process. It exits when the FIFO closes.
//
// A job outlives the connection that prepared it (`fastenv-job-outlives-preparing-connection`), so
// no line needs a connection kept open.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: fastenv-line-client SOCKET REQUESTS");
        std::process::exit(2);
    }
    let requests = match std::fs::File::open(&args[2]) {
        Ok(f) => BufReader::new(f),
        Err(e) => {
            eprintln!("fastenv-line-client: {}: {e}", args[2]);
            std::process::exit(2);
        }
    };
    let stdout = std::io::stdout();
    for line in requests.lines() {
        let Ok(line) = line else { break };
        let reply = exchange(&args[1], &line).unwrap_or_else(|e| {
            serde_json::json!({"ok": false, "error": {"kind": "transport", "message": e}})
                .to_string()
        });
        let mut out = stdout.lock();
        if writeln!(out, "{}", reply.trim_end())
            .and_then(|()| out.flush())
            .is_err()
        {
            break;
        }
    }
}

fn exchange(socket: &str, line: &str) -> Result<String, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("connect {socket}: {e}"))?;
    s.write_all(line.as_bytes())
        .and_then(|()| s.write_all(b"\n"))
        .and_then(|()| s.flush())
        .map_err(|e| format!("send: {e}"))?;
    let mut reply = String::new();
    BufReader::new(&s)
        .read_line(&mut reply)
        .map_err(|e| format!("read: {e}"))?;
    if reply.is_empty() {
        return Err("the server closed before replying".into());
    }
    Ok(reply)
}
