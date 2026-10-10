//! Where the `flowd` binary a client may auto-spawn comes from
//! (`flowd-lazy-spawn` §3): an explicit `FLOWD_BIN`, else the repository's
//! own release build, else `PATH` — never a `target/debug` build. Split from
//! `bound.rs` for size; see that file's module doc for the surrounding
//! protocol.

use std::path::{Path, PathBuf};

/// `docs/technical/lazy-spawn.md` §3's three-tier binary resolution, mirrored
/// exactly from `forgectl`'s own (`plugins/forgectl/skills/demo-loop/SKILL.md`,
/// "Binary resolution"): `$FLOWD_BIN` override, always wins; then
/// `<repo-root>/target/release/flowd` via `git rev-parse --show-toplevel`;
/// then `flowd` on `$PATH`. `target/debug/flowd` is excluded **at every
/// position**, including an explicit `$FLOWD_BIN` pointed at one — the same
/// rule forgectl's own resolution states for itself ("a debug build sitting
/// in a tree someone is actively editing is not a build anyone decided was
/// good enough"), and lazy-spawn.md §3 repeats verbatim for flowd.
///
/// Pure and independently testable: takes the three already-read inputs
/// rather than reading `std::env`/spawning `git` itself — this crate is
/// architecture.md's declared near-zero-*process*-I/O crate (`docs/architecture.md`'s
/// Overview table, enforced by
/// `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`),
/// so resolving `$FLOWD_BIN`/reading `$PATH`/spawning `git rev-parse
/// --show-toplevel` to find the three inputs below, and the actual `flowd`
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
    repo_root: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(bin) = flowd_bin {
        // `concurrent-ci-runs-killed-together`: an explicit `FLOWD_BIN` is the
        // whole answer. It used to fall through to the repo-root release
        // build when unusable, which defeated the one guard the forge-ci
        // tests had against spawning a real flowd: they blanked `FLOWD_BIN`
        // and `PATH`, the fallback found `target/release/flowd` anyway, and
        // that daemon's startup reconcile removed every live CI container.
        return is_usable_flowd_binary(bin).then(|| bin.to_path_buf());
    }
    if let Some(root) = repo_root {
        let candidate = root.join("target").join("release").join("flowd");
        if is_usable_flowd_binary(&candidate) {
            return Some(candidate);
        }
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

/// Whether `path` both exists as an executable file and is not a
/// `target/debug/` build — the two conditions `resolve_flowd_binary` applies
/// at every position.
fn is_usable_flowd_binary(path: &Path) -> bool {
    !is_under_target_debug(path) && is_executable_file(path)
}

/// True when `path` has `target` immediately followed by `debug` anywhere in
/// its components — catches `target/debug/flowd` itself and anything nested
/// under it, matching how a real cargo build tree is laid out.
fn is_under_target_debug(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    components
        .windows(2)
        .any(|pair| pair[0] == "target" && pair[1] == "debug")
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}
