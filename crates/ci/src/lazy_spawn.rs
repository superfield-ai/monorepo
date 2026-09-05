//! Client-side lazy spawn (`docs/technical/lazy-spawn.md`): before
//! `forge_core::bound::run_step`/`refuse_if_unreachable` connect to flowd's
//! socket, give a cold socket one chance to become a warm one.
//!
//! ## Why this lives in `forge-ci`, not `forge-core`
//!
//! `docs/technical/lazy-spawn.md` §2 and this feature's own acceptance
//! criteria describe the client auto-spawn as living on
//! `forge_core::bound::resolve_bound`/`refuse_if_unreachable` directly. That
//! turns out not to fit: `forge-core` is `docs/architecture.md`'s declared
//! near-zero-*process*-I/O crate — "spawning git, CI, or any other external
//! command is not [in scope], with one allowlisted exception: `ssh-keygen`"
//! — enforced by an executable check,
//! `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`
//! (`crates/core/src/db_tests/versions.rs`). Auto-spawn needs two real
//! process spawns that are neither `git`/`cargo`/CI nor `ssh-keygen`: `git
//! rev-parse --show-toplevel` to resolve the repo root (§3), and the actual
//! `flowd` binary once one is chosen. Putting either directly in
//! `crates/core/src/bound.rs` trips that architectural guard — confirmed by
//! actually trying it and watching the test fail, not assumed. See this
//! feature's own report for that as a discrepancy in `lazy-spawn.md`, which
//! was written without accounting for `forge-core`'s spawn boundary.
//!
//! `forge-ci` is where `crates/ci/src/exec.rs` already calls
//! `forge_core::bound::run_step`/`refuse_if_unreachable`, already depends on
//! `forge-git` (which owns the `git rev-parse` spawn via
//! [`forge_git::run_in`]), and already spawns processes throughout this
//! crate's own confinement/CI work — so the actual `Command::new` calls live
//! here, immediately before each of those two call sites, and
//! `forge_core::bound`'s two functions are untouched by this feature: still
//! a bare `connect`, still the same fixed refusal on failure.
//!
//! [`resolve_flowd_binary`](forge_core::bound::resolve_flowd_binary) (the
//! pure three-tier decision, no I/O) and
//! [`claim_unix_socket`](forge_core::bound::claim_unix_socket) (the
//! bind()-as-mutex primitive, socket syscalls only, no process spawn) both
//! stay in `forge-core` — neither one is the kind of I/O the architectural
//! boundary is about.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Give `socket_path` one chance to become reachable before the caller's own
/// connect attempt: if it already answers, do nothing (criterion 6 —
/// systemd-coexistence: never attempt a second spawn against a socket that
/// already answers). Otherwise, resolve a `flowd` binary
/// (`docs/technical/lazy-spawn.md` §3), spawn it detached, and poll briefly
/// for the socket to come up.
///
/// Never fatal on its own and reports nothing: a caller that calls this and
/// then still finds the socket unreachable is in exactly the position
/// `daemon.md` §4's fixed refusal already covers, and both
/// `forge_core::bound::run_step` and `refuse_if_unreachable` already turn
/// *any* connect failure into that same wording on their own next attempt.
pub fn ensure_flowd_reachable(socket_path: &Path) {
    if is_reachable(socket_path) {
        return;
    }
    let Some(binary) = resolve_flowd_binary_from_env() else {
        // No binary anywhere: fall through to the existing fixed refusal,
        // unchanged in wording (lazy-spawn.md §3).
        return;
    };
    let config_path = resolve_flowd_config_path_from_env();
    if spawn_flowd_detached(&binary, &config_path).is_err() {
        return;
    }
    poll_until_reachable(socket_path, spawn_poll_timeout_from_env());
}

fn is_reachable(socket_path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

fn poll_until_reachable(socket_path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if is_reachable(socket_path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// How long to poll a freshly-spawned flowd for its socket to become
/// connectable (`lazy-spawn.md` §2: "a short bounded window", explicitly not
/// `daemon.md` §4's full fixed-refusal timeout). Configurable via
/// `$FLOWD_SPAWN_TIMEOUT_SECS` — a few seconds is reasonable for a `--release`
/// binary starting cold; unset defaults to 5.
fn spawn_poll_timeout_from_env() -> Duration {
    let secs = std::env::var("FLOWD_SPAWN_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(5);
    Duration::from_secs(secs)
}

/// Spawn `binary --config config_path` detached: no inherited stdio, and in
/// its own process group so it outlives the caller's own lifetime and is not
/// signalled by whatever the caller's controlling terminal/job sends to the
/// caller's process group (e.g. a Ctrl-C during the CLI command that
/// triggered the spawn must not also kill the daemon it just started).
fn spawn_flowd_detached(binary: &Path, config_path: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(binary)
        .arg("--config")
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_child| ())
}

fn resolve_flowd_binary_from_env() -> Option<PathBuf> {
    let flowd_bin = std::env::var_os("FLOWD_BIN").map(PathBuf::from);
    let root = git_repo_root();
    let path_var = std::env::var_os("PATH");
    forge_core::bound::resolve_flowd_binary(
        flowd_bin.as_deref(),
        root.as_deref(),
        path_var.as_deref(),
    )
}

/// `git rev-parse --show-toplevel` from the current directory — the same
/// resolution `forgectl`'s own binary lookup uses for its position 2
/// (`plugins/common/commands/demo-loop.md`, "Binary resolution"). Goes
/// through [`forge_git::run_in`] rather than a bare `Command::new("git")`:
/// `forge-git` is this codebase's one declared owner of git-spawning
/// (`docs/architecture.md`'s dependency table), and this crate already uses
/// it elsewhere for the same reason.
fn git_repo_root() -> Option<PathBuf> {
    let result = forge_git::run_in("git", &["rev-parse", "--show-toplevel"], None);
    if !result.exit_ok {
        return None;
    }
    let trimmed = result.stdout.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

/// Which `config.yaml` to hand a freshly auto-spawned flowd via `--config`
/// (`lazy-spawn.md` §2: "the same config the caller would have used").
///
/// Nothing in this codebase resolves "the config file the caller would use"
/// as a value distinct from `Config::flowd_socket` — `Config`, `StepRequest`
/// and `CiExec` all carry a *socket path* end to end, never a flowd
/// config-*file* path (see this feature's own report for this as a second
/// discrepancy in `lazy-spawn.md`). Rather than threading a new field through
/// `Config`/`GlobalConfig`/`StepRequest`/`CiExec`/`WorkerRequest` for a
/// concept that exists nowhere else, auto-spawn resolves its own `--config`
/// value the same way it resolves `$FLOWD_BIN`: an explicit `$FLOWD_CONFIG`
/// override, else flowd's own hardcoded default
/// (`crates/flowd/src/main.rs`'s `DEFAULT_CONFIG_PATH`,
/// `/etc/flowd/config.yaml`) — the path both the systemd unit's `ExecStart`
/// and a bare `flowd` invocation already default to, so an operator who has
/// not deliberately put a non-default config elsewhere gets the same file
/// either way, exactly as intended.
fn resolve_flowd_config_path_from_env() -> PathBuf {
    std::env::var_os("FLOWD_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/flowd/config.yaml"))
}
