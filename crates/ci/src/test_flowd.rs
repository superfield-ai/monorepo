//! A real, in-process flowd, listening on a scratch unix socket, for this
//! crate's own tests. `flowd-switch-run-executor` moved capability
//! resolution and container spawn entirely out of process
//! (`RunExecutor::run_full_env_with_grants`), so a test that used to pass a
//! bare `&[CapabilityGrant]` into a pure function now needs something
//! actually listening on the other end of `Config::flowd_socket` — this is
//! that something, built from the real `forge_flowd` crate (a dev-dependency
//! of this crate only) rather than a hand-rolled stand-in that could drift
//! from what flowd actually does.
//!
//! `#[cfg(test)]` only: nothing here is reachable from `forge_ci`'s own
//! non-test code, and this crate does not depend on `forge-flowd` outside
//! `[dev-dependencies]`.

use std::path::PathBuf;

/// Bind a scratch socket, serve real `run_step` requests against it forever
/// on a background thread using `grants`, and return the socket path.
///
/// The thread is never joined — it outlives the test, and the process exits
/// at the end of the test binary. Each call gets its own scratch directory,
/// so tests never share a socket or a run/cache/log root with each other.
pub fn start(grants: Vec<forge_flowd::capability::CapabilityGrant>) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "forge-ci-test-flowd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create scratch flowd dir");
    let socket_path = dir.join("flowd.sock");
    let listener = forge_flowd::server::bind(&socket_path).expect("bind scratch flowd socket");
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("run"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
    };
    let socket_path_for_serve = socket_path.clone();
    std::thread::spawn(move || {
        // `idle_timeout: Duration::ZERO` disables `flowd-lazy-spawn`'s idle
        // self-exit (`crate::server::serve`'s own doc comment) — this test
        // double must keep serving for the whole test binary's lifetime,
        // regardless of gaps between requests.
        forge_flowd::server::serve(
            listener,
            &socket_path_for_serve,
            std::time::Duration::ZERO,
            &roots,
            move || grants.clone(),
        );
    });
    socket_path
}

/// [`start`] with no grants — every capability request is refused, exactly
/// the behaviour a caller that configured no `capability_grants:` on a real
/// node would see.
pub fn start_with_no_grants() -> PathBuf {
    start(Vec::new())
}

/// A socket path nothing is listening on — for tests that want to prove the
/// "flowd unreachable" refusal specifically, without spinning up a server at
/// all.
pub fn unreachable_socket() -> PathBuf {
    std::env::temp_dir().join(format!(
        "forge-ci-test-flowd-unreachable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}
