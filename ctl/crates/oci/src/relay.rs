//! `forge-egress-relay --listen <addr:port> --to <host:port>`
//!
//! The one way out of a granted `docker_api` run's isolated networks
//! (`docs/technical/ci-docker-proxy.md`, "Egress for a granted run's
//! children"). flowd runs it in a per-run container attached to the job's
//! egress network and to every network of the run. Every connection it
//! accepts goes to the one address it was started with, flowd's
//! `network_grants` proxy, which enforces the run's allow list. It reads
//! nothing from a connection to choose where to go, so a child cannot use
//! it to reach anything else.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut listen, mut to) = (None, None);
    while let Some(flag) = args.next() {
        let value = args.next();
        match (flag.as_str(), value) {
            ("--listen", Some(v)) => listen = Some(v),
            ("--to", Some(v)) => to = Some(v),
            ("--version", _) => {
                println!(
                    "forge-egress-relay {} ({}) · by superfield.co",
                    env!("CARGO_PKG_VERSION"),
                    env!("FORGE_GIT_COMMIT")
                );
                return;
            }
            (other, _) => fail(&format!("unknown or incomplete argument {other}")),
        }
    }
    let (Some(listen), Some(to)) = (listen, to) else {
        fail("usage: forge-egress-relay --listen <addr:port> --to <host:port>");
    };
    let listener = TcpListener::bind(&listen)
        .unwrap_or_else(|e| fail(&format!("cannot listen on {listen}: {e}")));
    eprintln!("forge-egress-relay: relaying {listen} to {to}");
    for client in listener.incoming().flatten() {
        let to = to.clone();
        std::thread::spawn(move || relay(client, &to));
    }
}

/// Copy both ways until each side closes.
fn relay(client: TcpStream, to: &str) {
    let Ok(upstream) = TcpStream::connect(to) else {
        let _ = client.shutdown(Shutdown::Both);
        return;
    };
    let _ = upstream.set_read_timeout(Some(Duration::from_secs(600)));
    let _ = client.set_read_timeout(Some(Duration::from_secs(600)));
    let (Ok(c2), Ok(u2)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let back = std::thread::spawn(move || pump(u2, c2));
    pump(client, upstream);
    let _ = back.join();
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

fn fail(why: &str) -> ! {
    eprintln!("forge-egress-relay: {why}");
    std::process::exit(2);
}
