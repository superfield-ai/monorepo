//! Start the Platform API for a test without a port race.
//!
//! The server binds `127.0.0.1:0` itself, so no test picks a port and releases it for another process to
//! take. The test waits for the server's own ready line, `platform development server listening on
//! http://<addr>` (or `https://<addr>` when it serves TLS), and reads the bound port from it. It never polls
//! the port.

// Each test file compiles this module on its own and uses part of it.
#![allow(dead_code)]

pub mod acceptance;
pub mod billing;
pub mod browser;
pub mod ccsd;
pub mod chromium;
pub mod defeat;
pub mod forge;
pub mod provider;
pub mod recovery;
pub mod release;

// The one private authority a client trusts, shared with `sf` (`SF_CA_FILE`).
#[path = "../../src/trust.rs"]
pub mod trust;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const READY: &str = "platform development server listening on ";

/// Set `PLATFORM_BIND=127.0.0.1:0`, spawn `cmd`, and wait for the ready line. Returns the child and its
/// port. Panics when the server exits or stays silent for 30 seconds. The caller's other settings stay.
pub fn spawn_ready(cmd: &mut Command) -> (Child, u16) {
    try_spawn_ready(cmd)
        .unwrap_or_else(|status| panic!("the API sent no ready line (exit status {status:?})"))
}

/// As [`spawn_ready`], but a server that exits or stays silent is reaped and its exit status returned.
pub fn try_spawn_ready(cmd: &mut Command) -> Result<(Child, u16), Option<ExitStatus>> {
    try_spawn_ready_on(cmd, "127.0.0.1:0")
}

/// As [`spawn_ready`], but bind `bind`, such as `0.0.0.0:0` for a TLS server on every interface.
pub fn spawn_ready_on(cmd: &mut Command, bind: &str) -> (Child, u16) {
    try_spawn_ready_on(cmd, bind)
        .unwrap_or_else(|status| panic!("the API sent no ready line (exit status {status:?})"))
}

/// As [`try_spawn_ready`], but bind `bind`. The ready line may name `http` or `https`.
pub fn try_spawn_ready_on(
    cmd: &mut Command,
    bind: &str,
) -> Result<(Child, u16), Option<ExitStatus>> {
    let mut child = cmd
        .env("PLATFORM_BIND", bind)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn superfield-platform");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    // Read the ready line, then keep draining so a later write never meets a closed pipe.
    std::thread::spawn(move || {
        let mut sent = false;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if !sent {
                let addr = line.strip_prefix(READY).and_then(|rest| {
                    rest.strip_prefix("http://")
                        .or_else(|| rest.strip_prefix("https://"))
                });
                if let Some(addr) = addr {
                    let _ = tx.send(addr.trim().to_string());
                    sent = true;
                }
            }
        }
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(addr) => {
            let port = addr
                .rsplit_once(':')
                .and_then(|(_, p)| p.parse().ok())
                .unwrap_or_else(|| panic!("no port in the ready line: {addr}"));
            Ok((child, port))
        }
        Err(_) => {
            let _ = child.kill();
            Err(child.wait().ok())
        }
    }
}
