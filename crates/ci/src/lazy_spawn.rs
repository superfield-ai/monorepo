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

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// flowd's own hardcoded default (`crates/flowd/src/main.rs`'s
/// `DEFAULT_CONFIG_PATH`) — the last tier of
/// [`resolve_flowd_config_path_from_env`].
const DEFAULT_FLOWD_CONFIG_PATH: &str = "/etc/flowd/config.yaml";

/// What one [`ensure_flowd_reachable`] call did and why, so a caller (or a
/// test) can tell the four ways a spawn attempt ends short of a reachable
/// socket apart instead of seeing only the same fixed refusal each time.
/// `daemon.md` §4's refusal wording is unchanged: this is extra information
/// beside it, never a replacement for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnOutcome {
    /// The socket already answered; nothing was spawned (systemd coexistence).
    AlreadyReachable,
    /// A flowd was spawned and its socket answered within the poll window.
    Spawned,
    /// No flowd binary was found (`lazy-spawn.md` §3).
    NoBinary,
    /// Launcher policy refused auto-spawn (isolated or external profile, or a
    /// caller-writable binary in a protected mode). Carries the policy's own
    /// wording.
    PolicyRefused(String),
    /// `spawn()` itself failed. Carries the OS error text.
    SpawnFailed(String),
    /// The spawn worked but the socket did not answer within `waited`.
    PollTimedOut { waited: Duration },
}

/// Every input [`ensure_flowd_reachable`] reads from the process environment,
/// passed explicitly so a test can drive the spawn path without mutating
/// process-global state.
#[derive(Debug, Clone)]
pub struct SpawnInputs {
    /// The resolved flowd binary, or `None` when resolution found nothing.
    pub binary: Option<PathBuf>,
    /// `$FLOWD_PROFILE`.
    pub profile: Option<String>,
    /// `$FLOWD_ENDPOINT`.
    pub endpoint: Option<String>,
    /// The `--config` value handed to the spawned binary.
    pub config_path: PathBuf,
    /// How long to poll the fresh daemon's socket.
    pub poll_timeout: Duration,
}

impl SpawnInputs {
    /// Read the inputs from the process environment, as the CLI does.
    pub fn from_env() -> Self {
        SpawnInputs {
            binary: resolve_flowd_binary_from_env(),
            profile: std::env::var("FLOWD_PROFILE").ok(),
            endpoint: std::env::var("FLOWD_ENDPOINT").ok(),
            config_path: resolve_flowd_config_path_from_env(),
            poll_timeout: spawn_poll_timeout_from_env(),
        }
    }
}

/// Give `socket_path` one chance to become reachable before the caller's own
/// connect attempt: if it already answers, do nothing (criterion 6 —
/// systemd-coexistence: never attempt a second spawn against a socket that
/// already answers). Otherwise, resolve a `flowd` binary
/// (`docs/technical/lazy-spawn.md` §3), spawn it detached, and poll briefly
/// for the socket to come up.
///
/// Never fatal on its own: a caller that calls this and then still finds the
/// socket unreachable is in exactly the position `daemon.md` §4's fixed
/// refusal already covers, and both `forge_core::bound::run_step` and
/// `refuse_if_unreachable` already turn *any* connect failure into that same
/// wording on their own next attempt. The returned [`SpawnOutcome`] says why
/// a spawn attempt did not end in a reachable socket; callers that only want
/// the old fire-and-forget behavior ignore it.
pub fn ensure_flowd_reachable(socket_path: &Path) -> SpawnOutcome {
    // Probe before reading the environment, so the already-reachable path
    // costs one connect and nothing else (as before).
    if is_reachable(socket_path) {
        return SpawnOutcome::AlreadyReachable;
    }
    ensure_flowd_reachable_with(socket_path, &SpawnInputs::from_env())
}

/// [`ensure_flowd_reachable`] with its environment inputs given explicitly.
pub fn ensure_flowd_reachable_with(socket_path: &Path, inputs: &SpawnInputs) -> SpawnOutcome {
    if is_reachable(socket_path) {
        return SpawnOutcome::AlreadyReachable;
    }
    let Some(binary) = inputs.binary.as_deref() else {
        // No binary anywhere: fall through to the existing fixed refusal,
        // unchanged in wording (lazy-spawn.md §3).
        return SpawnOutcome::NoBinary;
    };
    if let Err(refusal) = is_lazy_spawn_permitted(
        inputs.endpoint.as_deref(),
        inputs.profile.as_deref(),
        binary,
    ) {
        // Launcher policy refused auto-spawn (e.g. external authority, isolated service,
        // or caller-selected writable binary in protected mode).
        return SpawnOutcome::PolicyRefused(refusal.to_string());
    }
    if let Err(e) = spawn_flowd_detached(binary, &inputs.config_path) {
        return SpawnOutcome::SpawnFailed(e.to_string());
    }
    if poll_until_reachable(socket_path, inputs.poll_timeout) {
        SpawnOutcome::Spawned
    } else {
        SpawnOutcome::PollTimedOut {
            waited: inputs.poll_timeout,
        }
    }
}

/// Check whether client-side lazy-spawn is permitted by policy.
///
/// Per docs/flowd-transports.md §9 and docs/technical/daemon.md:
/// - Developer profile allows lazy startup for local loopback.
/// - An isolated service starts ONLY through trusted service management (systemd, etc.)
///   from installed executables; client lazy-spawn is refused.
/// - External endpoints must never be auto-spawned locally.
/// - Caller-selected writable binaries cannot be promoted into a protected authority.
pub fn is_lazy_spawn_permitted(
    endpoint_or_socket: Option<&str>,
    profile: Option<&str>,
    binary: &Path,
) -> Result<(), forge_flowd_client::LauncherRefusal> {
    let profile_enum = match profile {
        Some("isolated") | Some("isolated_local") => {
            forge_flowd_client::DeploymentProfile::IsolatedLocal
        }
        Some("external") | Some("external_authority") => {
            forge_flowd_client::DeploymentProfile::ExternalAuthority
        }
        _ => forge_flowd_client::DeploymentProfile::Developer,
    };

    let endpoint_str = endpoint_or_socket.unwrap_or("https://127.0.0.1:7443");
    let ep = forge_flowd_protocol::Endpoint {
        address: endpoint_str.to_string(),
        installation: "flowd".to_string(),
        trust: String::new(),
        session: String::new(),
    };

    let is_writable = is_writable_by_caller(binary);

    forge_flowd_client::LauncherPolicy::can_lazy_spawn(&ep, profile_enum, binary, is_writable)
}

fn is_writable_by_caller(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            return meta.permissions().mode() & 0o222 != 0;
        }
    }
    !path
        .metadata()
        .map(|m| m.permissions().readonly())
        .unwrap_or(true)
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
/// (`plugins/forgectl/skills/demo-loop/SKILL.md`, "Binary resolution"). Goes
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
/// config-*file* path (see `flowd-lazy-spawn`'s own report for this as a
/// discrepancy in `lazy-spawn.md`). Rather than threading a new field through
/// `Config`/`GlobalConfig`/`StepRequest`/`CiExec`/`WorkerRequest`, auto-spawn
/// resolves its own `--config` value from the environment.
///
/// Three tiers, not two. The original two — `$FLOWD_CONFIG`, else flowd's own
/// hardcoded `/etc/flowd/config.yaml` — silently broke auto-spawn outright on
/// every host whose flowd config is *not* at the system path, which is the
/// entire dogfood posture this feature exists to serve
/// (`lazy-spawn.md` §1: "a host that may be shared with other people who
/// never asked for a new privileged-adjacent daemon to exist" — such a host
/// has no `/etc/flowd` at all). The failure was invisible: the spawned flowd
/// exits immediately with `refusing to start: /etc/flowd/config.yaml: No such
/// file or directory`, `spawn()` itself still returns `Ok`, and
/// `ensure_flowd_reachable` reports nothing by design — so the caller just saw
/// the ordinary "flowd is not running" refusal and no evidence a spawn had
/// even been attempted. The user-level path closes that gap, and is checked
/// for existence rather than assumed so a host that *does* keep its config at
/// the system path is unaffected.
fn resolve_flowd_config_path_from_env() -> PathBuf {
    resolve_flowd_config_path(
        std::env::var_os("FLOWD_CONFIG").as_deref(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        &|path: &Path| path.exists(),
    )
}

/// The pure decision behind [`resolve_flowd_config_path_from_env`], with the
/// three environment reads and the filesystem probe passed in — mirroring
/// [`forge_core::bound::resolve_flowd_binary`], which is pure for the same
/// reason: process environment is global mutable state and untestable in a
/// parallel suite.
fn resolve_flowd_config_path(
    flowd_config: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(explicit) = flowd_config.filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    if let Some(user) = user_flowd_config_path(xdg_config_home, home) {
        if exists(&user) {
            return user;
        }
    }
    PathBuf::from(DEFAULT_FLOWD_CONFIG_PATH)
}

/// `$XDG_CONFIG_HOME/flowd/config.yaml`, falling back to
/// `$HOME/.config/flowd/config.yaml` — the path a dogfooding operator
/// actually passes to `flowd --config`, and the one whose `socket:` key names
/// the socket the client is already waiting on.
fn user_flowd_config_path(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let base = xdg_config_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("flowd").join("config.yaml"))
}

#[cfg(test)]
mod config_path_tests {
    use super::*;
    use std::ffi::OsStr;

    fn never(_: &Path) -> bool {
        false
    }
    fn always(_: &Path) -> bool {
        true
    }

    #[test]
    fn flowd_config_env_wins_outright() {
        let got = resolve_flowd_config_path(
            Some(OsStr::new("/somewhere/custom.yaml")),
            Some(OsStr::new("/home/u/.config")),
            Some(OsStr::new("/home/u")),
            &always,
        );
        assert_eq!(got, PathBuf::from("/somewhere/custom.yaml"));
    }

    /// The regression this tier exists for: a dogfood host with its config
    /// under `$HOME/.config` and no `/etc/flowd` at all used to get the
    /// system path, spawn a flowd that exited instantly, and report only
    /// "flowd is not running".
    #[test]
    fn an_existing_user_config_beats_the_system_path() {
        let got = resolve_flowd_config_path(None, None, Some(OsStr::new("/home/u")), &always);
        assert_eq!(got, PathBuf::from("/home/u/.config/flowd/config.yaml"));
    }

    #[test]
    fn xdg_config_home_is_preferred_over_home_dot_config() {
        let got = resolve_flowd_config_path(
            None,
            Some(OsStr::new("/xdg")),
            Some(OsStr::new("/home/u")),
            &always,
        );
        assert_eq!(got, PathBuf::from("/xdg/flowd/config.yaml"));
    }

    /// A host that really does keep its config at the system path is
    /// unaffected — the user tier is probed for existence, not assumed.
    #[test]
    fn a_missing_user_config_falls_through_to_the_system_path() {
        let got = resolve_flowd_config_path(None, None, Some(OsStr::new("/home/u")), &never);
        assert_eq!(got, PathBuf::from(DEFAULT_FLOWD_CONFIG_PATH));
    }

    #[test]
    fn no_home_at_all_still_yields_the_system_path() {
        let got = resolve_flowd_config_path(None, None, None, &always);
        assert_eq!(got, PathBuf::from(DEFAULT_FLOWD_CONFIG_PATH));
    }
}
