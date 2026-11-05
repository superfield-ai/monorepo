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
// REQUESTS is a FIFO the harness writes. Each line read from it is sent on a connection to SOCKET, and
// the first reply line is written to stdout. A line that starts with `held ` is sent, without that
// word, on this process's one held connection, opened on first use and opened again if the server
// closed it. Every other line is sent exactly as read on a fresh connection, which is closed after its
// first reply line (a stream open returns its opening reply). The harness puts the token in the line,
// so this program decides nothing: it is only the sending process. It exits when the FIFO closes.
//
// Why a held connection. The server launches a job's fastenv-ns from the thread serving the connection
// that sent `prepare`, and fastenv-ns sets a parent-death signal, so a job prepared on a connection
// that then closes is killed. A job's own lifecycle lines go on the held connection.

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
    let mut held: Option<BufReader<UnixStream>> = None;
    for line in requests.lines() {
        let Ok(line) = line else { break };
        let result = match line.strip_prefix("held ") {
            Some(l) => exchange_held(&args[1], &mut held, l),
            None => exchange(&args[1], &line),
        };
        let reply = result.unwrap_or_else(|e| {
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

fn exchange_held(
    socket: &str,
    held: &mut Option<BufReader<UnixStream>>,
    line: &str,
) -> Result<String, String> {
    for _ in 0..2 {
        if held.is_none() {
            let s = UnixStream::connect(socket).map_err(|e| format!("connect {socket}: {e}"))?;
            *held = Some(BufReader::new(s));
        }
        let r = held.as_mut().expect("just opened");
        let sent = {
            let w = r.get_mut();
            w.write_all(line.as_bytes())
                .and_then(|()| w.write_all(b"\n"))
                .and_then(|()| w.flush())
        };
        let mut reply = String::new();
        if sent.is_ok() && r.read_line(&mut reply).is_ok_and(|n| n > 0) {
            return Ok(reply);
        }
        // The server closed the held connection: open it again once.
        *held = None;
    }
    Err("the held connection closed twice".into())
}
