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

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
    /// The config to hand the spawned flowd, or the refusal naming why
    /// none could be defaulted.
    pub config_path: Result<PathBuf, String>,
    /// How long to poll the fresh daemon's socket.
    pub poll_timeout: Duration,
}

impl SpawnInputs {
    /// Read the inputs from the process environment, as the CLI does.
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var_os(key))
    }

    /// The same resolution as [`SpawnInputs::from_env`], reading each
    /// variable through `lookup` instead of the process environment
    /// (`tests-never-mutate-process-env`: a test overlays the variables it
    /// cares about rather than calling `std::env::set_var`, which is
    /// undefined behaviour once the harness has started its threads).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        let text = |key: &str| lookup(key).and_then(|v| v.into_string().ok());
        SpawnInputs {
            binary: resolve_flowd_binary_from(
                lookup("FLOWD_BIN").as_deref(),
                lookup("PATH").as_deref(),
            ),
            profile: text("FLOWD_PROFILE"),
            endpoint: text("FLOWD_ENDPOINT"),
            config_path: resolve_flowd_config_path(
                lookup("FLOWD_CONFIG").as_deref(),
                lookup("XDG_CONFIG_HOME").as_deref(),
                lookup("HOME").as_deref(),
            ),
            poll_timeout: spawn_poll_timeout(text("FLOWD_SPAWN_TIMEOUT_SECS").as_deref()),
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
    // `concurrent-ci-runs-killed-together`: the spawned daemon reads
    // `config_path` and reconciles that config's run_root on startup —
    // removing every container of a flowd already serving there. So a spawn
    // is only ever for the socket that config names; asked about any other
    // socket (a test's scratch path, a typo), there is nothing to start.
    let config_path = match &inputs.config_path {
        Ok(path) => path,
        Err(why) => return SpawnOutcome::PolicyRefused(why.clone()),
    };
    if let Err(why) = socket_is_the_configured_daemons(socket_path, config_path) {
        return SpawnOutcome::PolicyRefused(why);
    }
    if let Err(e) = spawn_flowd_detached(binary, config_path) {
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
fn spawn_poll_timeout(value: Option<&str>) -> Duration {
    let secs = value.and_then(|s| s.parse::<u64>().ok()).unwrap_or(5);
    Duration::from_secs(secs)
}

/// Does `config_path` name `socket_path` as the daemon's socket? `Err` names
/// why not: the config cannot be read, names no socket, or names another.
/// Only a `socket:` line is read, with no claim to understand the rest of
/// flowd's config: an auto-spawn for a socket the config does not name is
/// never right, whatever else the file says.
pub fn socket_is_the_configured_daemons(
    socket_path: &Path,
    config_path: &Path,
) -> Result<(), String> {
    let text = std::fs::read_to_string(config_path).map_err(|e| {
        format!(
            "not spawning flowd for {}: its config {} cannot be read ({e})",
            socket_path.display(),
            config_path.display()
        )
    })?;
    // flowd's config.yaml says `socket: <path>`; the serve harness this
    // crate's tests spawn says `socket=<path>`. One line is all that is read,
    // in either spelling, with no claim to understand the rest of the file.
    let configured = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| {
            l.strip_prefix("socket:")
                .or_else(|| l.strip_prefix("socket="))
                .map(|v| v.trim().trim_matches(['"', '\'']))
        })
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let Some(configured) = configured else {
        return Err(format!(
            "not spawning flowd for {}: its config {} names no socket",
            socket_path.display(),
            config_path.display()
        ));
    };
    let same = configured == socket_path
        || match (
            std::fs::canonicalize(&configured),
            std::fs::canonicalize(socket_path),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
        || normalize(&configured) == normalize(socket_path);
    if same {
        Ok(())
    } else {
        Err(format!(
            "not spawning flowd for {}: {} configures the daemon at {}; a flowd started for \
             another socket would reconcile (remove) the running daemon's containers",
            socket_path.display(),
            config_path.display(),
            configured.display()
        ))
    }
}

/// Component-wise normalisation without touching the filesystem (the socket
/// may not exist yet on either side).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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

fn resolve_flowd_binary_from(
    flowd_bin: Option<&OsStr>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    let root = git_repo_root();
    forge_core::bound::resolve_flowd_binary(flowd_bin.map(Path::new), root.as_deref(), path_var)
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
/// Two tiers. `$FLOWD_CONFIG` is the explicit choice and wins outright;
/// otherwise the same-user config (`$XDG_CONFIG_HOME/flowd/config.yaml`,
/// `flowd-xdg-default-paths`) — the very path a `flowd` started with no
/// `--config` reads, so a spawned daemon and its client agree by
/// construction. The system config is never a fallback: a protected install
/// names it through `$FLOWD_CONFIG`. With no `HOME` or XDG directory at all
/// there is no default, and the spawn is refused by name. The environment
/// reads are passed in: process environment is global mutable state and
/// untestable in a parallel suite.
fn resolve_flowd_config_path(
    flowd_config: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = flowd_config.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(explicit));
    }
    let env = forge_core::config::XdgEnv {
        config_home: xdg_config_home,
        home,
        ..Default::default()
    };
    forge_core::config::FlowdLayout::user(&env)
        .map(|layout| layout.config)
        .ok_or_else(|| forge_core::config::NO_USER_LAYOUT_REFUSAL.to_string())
}

#[cfg(test)]
mod config_path_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn flowd_config_env_wins_outright() {
        let got = resolve_flowd_config_path(
            Some(OsStr::new("/somewhere/custom.yaml")),
            Some(OsStr::new("/home/u/.config")),
            Some(OsStr::new("/home/u")),
        );
        assert_eq!(got, Ok(PathBuf::from("/somewhere/custom.yaml")));
    }

    /// `flowd-xdg-default-paths`: the user config is the default whether or
    /// not it exists yet, so a host with a system config does not silently
    /// redirect a same-user client onto it.
    #[test]
    fn the_user_config_is_the_default_without_probing() {
        let got = resolve_flowd_config_path(None, None, Some(OsStr::new("/home/u")));
        assert_eq!(got, Ok(PathBuf::from("/home/u/.config/flowd/config.yaml")));
    }

    #[test]
    fn xdg_config_home_is_preferred_over_home_dot_config() {
        let got =
            resolve_flowd_config_path(None, Some(OsStr::new("/xdg")), Some(OsStr::new("/home/u")));
        assert_eq!(got, Ok(PathBuf::from("/xdg/flowd/config.yaml")));
    }

    #[test]
    fn no_home_at_all_refuses_by_name_and_never_picks_the_system_config() {
        let why = resolve_flowd_config_path(None, None, None).unwrap_err();
        assert!(why.contains("no HOME or XDG directories"), "{why}");
        assert!(why.contains("--config"), "{why}");
    }
}

#[cfg(test)]
mod socket_match_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-lazy-spawn-socket-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_configured_socket_is_spawnable_and_any_other_is_refused_by_name() {
        let dir = scratch("match");
        let config = dir.join("config.yaml");
        let socket = dir.join("run").join("flowd.sock");
        std::fs::write(
            &config,
            format!(
                "socket: {}\nrun_root: {}\n",
                socket.display(),
                dir.join("runs").display()
            ),
        )
        .unwrap();
        assert_eq!(socket_is_the_configured_daemons(&socket, &config), Ok(()));
        let other = dir.join("elsewhere.sock");
        let why = socket_is_the_configured_daemons(&other, &config).unwrap_err();
        assert!(
            why.contains("elsewhere.sock") && why.contains("flowd.sock"),
            "{why}"
        );
        assert!(why.contains("reconcile"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_config_that_names_no_socket_or_cannot_be_read_refuses() {
        let dir = scratch("nosocket");
        let config = dir.join("config.yaml");
        std::fs::write(&config, "run_root: /tmp/x\n").unwrap();
        let why = socket_is_the_configured_daemons(Path::new("/tmp/a.sock"), &config).unwrap_err();
        assert!(why.contains("names no socket"), "{why}");
        let why =
            socket_is_the_configured_daemons(Path::new("/tmp/a.sock"), &dir.join("missing.yaml"))
                .unwrap_err();
        assert!(why.contains("cannot be read"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole refusal through the public entry point: a usable binary, a
    /// permitted policy, and a config naming another socket — nothing is
    /// spawned.
    #[test]
    fn ensure_flowd_reachable_refuses_before_spawning_for_a_socket_the_config_does_not_name() {
        let dir = scratch("refuse");
        let config = dir.join("config.yaml");
        std::fs::write(&config, "socket: /tmp/some-other-daemon.sock\n").unwrap();
        // A "binary" that would scream if it ran.
        let binary = dir.join("flowd");
        std::fs::write(
            &binary,
            "#!/bin/sh\ntouch \"$(dirname \"$0\")/SPAWNED\"\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inputs = SpawnInputs {
            binary: Some(binary.clone()),
            profile: None,
            endpoint: None,
            config_path: Ok(config.clone()),
            poll_timeout: std::time::Duration::from_millis(50),
        };
        let outcome = ensure_flowd_reachable_with(&dir.join("asked.sock"), &inputs);
        assert!(
            matches!(&outcome, SpawnOutcome::PolicyRefused(why) if why.contains("some-other-daemon.sock")),
            "{outcome:?}"
        );
        assert!(!dir.join("SPAWNED").exists(), "the binary was spawned");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
