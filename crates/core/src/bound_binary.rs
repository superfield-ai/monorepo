//! Where the `flowd` binary a client may auto-spawn comes from
//! (`flowd-lazy-spawn` §3, as amended by `path-binaries-only-code`): an
//! explicit `FLOWD_BIN`, else `PATH` — never a cargo build under `target/`. Split from
//! `bound.rs` for size; see that file's module doc for the surrounding
//! protocol.

use std::path::{Path, PathBuf};

/// `docs/technical/lazy-spawn.md` §3's binary resolution, mirrored from
/// `forgectl`'s own (`plugins/forgectl/skills/demo-loop/SKILL.md`, "Binary
/// resolution"): `$FLOWD_BIN` override, always wins; then `flowd` on
/// `$PATH`. A cargo build under `target/debug` or `target/release` is
/// excluded **at every position**, including an explicit `$FLOWD_BIN`
/// pointed at one: both are work in progress, and only an installed release
/// drives work (`AGENTS.md`, "Which binary drives the work"). The
/// repo-root `target/release/flowd` tier this used to have is how, on
/// 2026-10-18, a daemon was auto-spawned from a build nobody had installed.
///
/// Pure and independently testable: takes the three already-read inputs
/// rather than reading `std::env` itself — this crate is
/// architecture.md's declared near-zero-*process*-I/O crate (`docs/architecture.md`'s
/// Overview table, enforced by
/// `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`),
/// so resolving `$FLOWD_BIN`/reading `$PATH` to find the inputs below, and
/// the actual `flowd`
/// spawn once a binary is chosen, both live in `forge_ci::lazy_spawn`
/// instead — the real caller `forge_ci::exec`, which already spawns
/// processes throughout this crate's own confinement/git work. This
/// function is the one piece of §3's rule that has no I/O of its own, so it
/// stays here, shared and independently testable without mutating
/// process-global environment state (this repo's own rule against
/// `std::env::set_var` in tests racing `cargo test`'s parallel threads —
/// `crates/git/src/lib.rs`'s doc comment on `run_in_env`).
pub fn resolve_flowd_binary(
    flowd_bin: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(bin) = flowd_bin {
        // `concurrent-ci-runs-killed-together`: an explicit `FLOWD_BIN` is the
        // whole answer. It used to fall through to a repo-root release
        // build when unusable, which defeated the one guard the forge-ci
        // tests had against spawning a real flowd: they blanked `FLOWD_BIN`
        // and `PATH`, the fallback found `target/release/flowd` anyway, and
        // that daemon's startup reconcile removed every live CI container.
        return is_usable_flowd_binary(bin).then(|| bin.to_path_buf());
    }
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join("flowd");
            if is_usable_flowd_binary(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether `path` both exists as an executable file and is not a cargo
/// build — the two conditions `resolve_flowd_binary` applies at every
/// position.
fn is_usable_flowd_binary(path: &Path) -> bool {
    !is_cargo_build(path) && is_executable_file(path)
}

/// True when `path` has `target` immediately followed by `debug` or
/// `release` anywhere in its components — catches `target/release/flowd`
/// itself and anything nested under either, matching how a real cargo build
/// tree is laid out.
fn is_cargo_build(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    components
        .windows(2)
        .any(|pair| pair[0] == "target" && (pair[1] == "debug" || pair[1] == "release"))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}
