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

use forge_flowd::server::{self, ServerRoots};
use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1);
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
        profile: Default::default(),
    };
    server::serve(
        listener,
        &socket_path,
        std::time::Duration::from_secs(idle_secs),
        &roots,
        server::NodeGrants::default,
        forge_flowd::gate::GateContext::default,
    );
}
