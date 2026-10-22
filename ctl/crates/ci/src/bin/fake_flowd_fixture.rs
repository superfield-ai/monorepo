//! A minimal stand-in "flowd" used only by `forge-ci`'s own lazy-spawn
//! integration tests (`docs/technical/lazy-spawn.md`,
//! `crates/ci/src/lazy_spawn.rs`, `crates/ci/tests/lazy_spawn.rs`).
//!
//! `crates/flowd` (the real daemon) is not a normal (non-dev) dependency of
//! `forge-ci` — only a `[dev-dependencies]` one (`crate::test_flowd`, this
//! crate's own doc comment on why) — and this binary target is compiled
//! unconditionally, not only under `#[cfg(test)]`, so it cannot reach into
//! `forge-flowd` either. Testing `lazy_spawn::ensure_flowd_reachable`'s
//! actual `Command::new(binary).spawn()` path needs something spawnable as a
//! genuine separate OS process, not an in-process thread, so this is a tiny
//! second binary in the same package: it shares
//! [`forge_core::bound::claim_unix_socket`] (the same bind()-as-mutex
//! primitive the real `crates/flowd::server::bind` wraps) and speaks just
//! enough of the real wire protocol (`forge_core::bound::wire`) to prove a
//! client got a real answer from a separately spawned process, not a
//! coincidence of the caller's own in-process fake.
//!
//! Usage: `fake_flowd_fixture --config <path>`, matching the real flowd's own
//! `--config` CLI contract (`crates/flowd/src/main.rs`) —
//! `lazy_spawn::ensure_flowd_reachable` invokes whatever binary it resolves
//! the same way regardless of which one it is. The config file is a tiny ad
//! hoc `key=value`-per-line format (no
//! YAML/serde dependency needed for a test fixture): `socket=<path>`
//! (required), `idle_timeout_secs=<n>` (default 1800), `marker=<path>`
//! (optional — touched once at startup so a test can assert whether this
//! fixture was ever invoked at all, the "no spawn attempted" side of the
//! systemd-coexistence test).

use forge_core::bound::wire::{self, RunStepResponse};
use forge_core::bound::{claim_unix_socket, ClaimError};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct FixtureConfig {
    socket: PathBuf,
    idle_timeout_secs: u64,
    marker: Option<PathBuf>,
}

fn main() {
    let config_path = parse_config_arg();
    let config = read_ad_hoc_config(&config_path);

    if let Some(marker) = &config.marker {
        let _ = std::fs::write(marker, format!("{}\n", std::process::id()));
    }

    let listener = match claim_unix_socket(&config.socket) {
        Ok(listener) => listener,
        Err(ClaimError::AlreadyServing) => {
            // Lost the race: exactly what lazy-spawn.md §4 says the loser
            // does — exit cleanly, not as an error.
            std::process::exit(0);
        }
        Err(ClaimError::Io(e)) => {
            eprintln!("fake_flowd_fixture: bind error: {e}");
            std::process::exit(1);
        }
    };
    listener.set_nonblocking(true).expect("set_nonblocking");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o660));
    }

    let idle_timeout = Duration::from_secs(config.idle_timeout_secs);
    let mut last_activity = Instant::now();
    loop {
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                stream.set_nonblocking(false).ok();
                let _ = handle_one(&mut stream);
                last_activity = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if config.idle_timeout_secs > 0 && last_activity.elapsed() >= idle_timeout {
                    let _ = std::fs::remove_file(&config.socket);
                    std::process::exit(0);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Reads one length-prefixed frame and answers with a trivial `Ran` — this
/// fixture does not need to interpret the request meaningfully, only to
/// prove that *some* separately-spawned process received it and answered
/// over the real wire protocol.
fn handle_one(stream: &mut UnixStream) -> std::io::Result<()> {
    let _frame = wire::read_frame(stream)?;
    let response = RunStepResponse::Ran {
        exit_code: Some(0),
        stdout: format!("fake_flowd_fixture pid={}", std::process::id()),
        stderr: String::new(),
        duration_ms: 0,
        container_bytes: None,
        failed_command: None,
        cache_partitions: Vec::new(),
        sandbox: None,
    };
    let payload = serde_json::to_vec(&response).expect("encode response");
    wire::write_frame(stream, &payload)
}

fn parse_config_arg() -> PathBuf {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" {
            if let Some(path) = args.next() {
                return PathBuf::from(path);
            }
        } else if let Some(path) = arg.strip_prefix("--config=") {
            return PathBuf::from(path);
        }
    }
    panic!("fake_flowd_fixture requires --config <path>");
}

fn read_ad_hoc_config(path: &PathBuf) -> FixtureConfig {
    let mut text = String::new();
    std::fs::File::open(path)
        .unwrap_or_else(|e| {
            panic!(
                "fake_flowd_fixture: cannot open config {}: {e}",
                path.display()
            )
        })
        .read_to_string(&mut text)
        .expect("read config");
    let mut socket = None;
    let mut idle_timeout_secs = 1800;
    let mut marker = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("socket=") {
            socket = Some(PathBuf::from(v));
        } else if let Some(v) = line.strip_prefix("idle_timeout_secs=") {
            idle_timeout_secs = v.parse().unwrap_or(1800);
        } else if let Some(v) = line.strip_prefix("marker=") {
            marker = Some(PathBuf::from(v));
        }
    }
    FixtureConfig {
        socket: socket.expect("fake_flowd_fixture config needs a socket= line"),
        idle_timeout_secs,
        marker,
    }
}
