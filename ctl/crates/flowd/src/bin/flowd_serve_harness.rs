//! Test-only harness for `flowd-lazy-spawn`'s idle-exit and bind-race tests
//! (`crates/flowd/src/server.rs`'s own test module).
//!
//! It calls the real, production `crate::server::bind`/`crate::server::serve`
//! directly — the exact functions `src/main.rs` calls — bypassing only what
//! those tests are not about: the startup self-check (`docs/technical/daemon.md`
//! §3, which needs a real `flowd` system user and root-owned paths this
//! sandbox may or may not have), config.yaml/policy.yaml parsing, and the
//! `docker --version` check. A regression in `bind` or `serve` themselves is
//! what makes a test using this harness fail; a difference between this
//! harness and `main.rs` cannot, because both call the same two functions.
//!
//! `serve` calls `std::process::exit(0)` on idle timeout and `main`-style
//! `eprintln!`+return on a lost bind race — both fine here precisely because
//! this is its own OS process: exercising that exit path inside `cargo test`'s
//! own process directly (rather than through a subprocess) would kill the
//! whole test binary mid-run, taking every other test sharing that process
//! down with it.
//!
//! Usage: `flowd_serve_harness <socket-path> <idle-timeout-secs> [run-root]`
//! or, the way `forge_ci::lazy_spawn` launches a flowd, `flowd_serve_harness
//! --config <file>` where the file holds `socket=<path>` and
//! `idle_timeout_secs=<n>` lines (and optionally `run_root=<dir>`).
//!
//! Test knob: with `$FLOWD_HARNESS_IDLE_EXIT_DELAY_MS` set (in this child's
//! own environment), the daemon pauses that long at the moment it decides to
//! idle out, after creating `<socket>.idle-window` (removed again when the pause
//! ends) so a test can tell the window is open, and writes
//! `<socket>.idle-aborted` if the daemon then stays up to serve a connection
//! that arrived in the window. It is how the idle-start tests hold the daemon inside
//! the window deterministically.

use forge_flowd::server::{self, ServerRoots};
use std::path::PathBuf;

/// `(socket, idle secs, run root)` from either argument shape.
fn parse_args() -> (PathBuf, u64, PathBuf) {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("--config") {
        args.next();
        let file = args.next().expect("flowd_serve_harness: --config <file>");
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("flowd_serve_harness: cannot read {file}: {e}"));
        let (mut socket, mut idle, mut run_root) = (None, 1800, None);
        for line in text.lines().map(str::trim) {
            if let Some(v) = line.strip_prefix("socket=") {
                socket = Some(PathBuf::from(v));
            } else if let Some(v) = line.strip_prefix("idle_timeout_secs=") {
                idle = v.parse().expect("flowd_serve_harness: idle_timeout_secs");
            } else if let Some(v) = line.strip_prefix("run_root=") {
                run_root = Some(PathBuf::from(v));
            }
        }
        return (
            socket.expect("flowd_serve_harness: config needs socket="),
            idle,
            run_root.unwrap_or_else(std::env::temp_dir),
        );
    }
    let socket_path = PathBuf::from(args.next().expect("flowd_serve_harness: socket path"));
    let idle_secs: u64 = args
        .next()
        .expect("flowd_serve_harness: idle timeout secs")
        .parse()
        .expect("flowd_serve_harness: idle timeout secs must be a number");
    let run_root = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    (socket_path, idle_secs, run_root)
}

fn main() {
    let (socket_path, idle_secs, run_root) = parse_args();

    let listener = match server::bind(&socket_path) {
        Ok(listener) => listener,
        Err(server::BindError::LostRace) => {
            eprintln!("flowd_serve_harness: lost the bind race, exiting");
            std::process::exit(0);
        }
        Err(server::BindError::Io(e)) => {
            eprintln!("flowd_serve_harness: bind error: {e}");
            std::process::exit(1);
        }
    };

    let roots = ServerRoots {
        run_root: run_root.clone(),
        cache_root: run_root.join("cache"),
        log_root: run_root.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let delay = std::env::var("FLOWD_HARNESS_IDLE_EXIT_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_millis);
    let window_marker = {
        let mut name = socket_path.as_os_str().to_os_string();
        name.push(".idle-window");
        PathBuf::from(name)
    };
    let aborted_marker = {
        let mut name = socket_path.as_os_str().to_os_string();
        name.push(".idle-aborted");
        PathBuf::from(name)
    };
    server::serve_with_idle_hook(
        listener,
        &socket_path,
        std::time::Duration::from_secs(idle_secs),
        &roots,
        server::NodeGrants::default,
        forge_flowd::gate::GateContext::default,
        move |stage| match stage {
            server::IdleStage::Decided => {
                if let Some(delay) = delay {
                    let _ = std::fs::write(&window_marker, b"open");
                    std::thread::sleep(delay);
                    let _ = std::fs::remove_file(&window_marker);
                }
            }
            server::IdleStage::Aborted => {
                let _ = std::fs::write(&aborted_marker, b"stayed");
            }
        },
    );
}
