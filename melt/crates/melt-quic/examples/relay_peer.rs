//! A melt-quic server or client as one program, for a job to run. fastenv links no melt crate, so
//! its grant-host datagram ingress test
//! (`crates/fastenv/tests/network_datagrams.rs`,
//! `grant_host_a_quic_server_in_a_job_answers_a_host_client_and_a_client_in_another_job`) builds
//! this example and runs it inside its jobs.
//!
//! Both ends use mutual TLS. `<dir>` holds `ca.pem`, and `server.pem` with `server.key` or
//! `client.pem` with `client.key`.
//!
//! ```text
//! relay_peer serve <addr> <dir>
//! relay_peer call <addr> <dir> <body> [<report file>]
//! ```

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use melt_quic::{BlockingClient, BlockingServer, Identity, Peer, RequestHead, TraceContext, Trust};

/// How long `call` keeps trying while the path to the server comes up.
const CALL_WITHIN: Duration = Duration::from_secs(30);

fn read(dir: &Path, file: &str) -> Result<Vec<u8>, String> {
    std::fs::read(dir.join(file)).map_err(|e| format!("{file}: {e}"))
}

fn credentials(dir: &Path, who: &str) -> Result<(Identity, Trust), String> {
    let identity = Identity::from_pem(
        &read(dir, &format!("{who}.pem"))?,
        &read(dir, &format!("{who}.key"))?,
    )
    .map_err(|e| e.to_string())?;
    let trust = Trust::from_ca_pem(&read(dir, "ca.pem")?).map_err(|e| e.to_string())?;
    Ok((identity, trust))
}

fn serve(addr: SocketAddr, dir: &Path) -> Result<(), String> {
    let (identity, trust) = credentials(dir, "server")?;
    let _server = BlockingServer::bind(
        addr,
        &identity,
        &trust,
        |_: Peer, _: RequestHead, body: Vec<u8>| {
            let mut out = b"served:".to_vec();
            out.extend_from_slice(&body);
            (200, out)
        },
    )
    .map_err(|e| e.to_string())?;
    loop {
        std::thread::park();
    }
}

fn call(addr: SocketAddr, dir: &Path, body: &str) -> Result<String, String> {
    let deadline = Instant::now() + CALL_WITHIN;
    loop {
        let (identity, trust) = credentials(dir, "client")?;
        let reply = BlockingClient::new(addr, "localhost", &identity, &trust)
            .and_then(|c| c.call("queue.claim", &TraceContext::new_root(), body.as_bytes()));
        match reply {
            Ok(r) => return Ok(format!("{} {}", r.status, String::from_utf8_lossy(&r.body))),
            Err(e) if Instant::now() >= deadline => return Err(e.to_string()),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let usage =
        "usage: relay_peer serve <addr> <dir> | relay_peer call <addr> <dir> <body> [<report>]";
    let [mode, addr, dir, rest @ ..] = args else {
        return Err(usage.to_owned());
    };
    let addr: SocketAddr = addr.parse().map_err(|e| format!("{addr}: {e}"))?;
    let dir = Path::new(dir);
    match (mode.as_str(), rest) {
        ("serve", []) => serve(addr, dir),
        ("call", [body, report @ ..]) => {
            let out = call(addr, dir, body).unwrap_or_else(|e| format!("failed {e}"));
            println!("{out}");
            if let [report] = report {
                // Written whole and then renamed, so a reader never sees half of it.
                let tmp = format!("{report}.tmp");
                std::fs::write(&tmp, &out)
                    .and_then(|()| std::fs::rename(&tmp, report))
                    .map_err(|e| format!("{report}: {e}"))?;
            }
            Ok(())
        }
        _ => Err(usage.to_owned()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("relay_peer: {e}");
        std::process::exit(1);
    }
}
