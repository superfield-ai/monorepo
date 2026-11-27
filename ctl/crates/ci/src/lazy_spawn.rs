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
//! pure two-tier decision, no I/O) and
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
    /// `spawn()` itself failed, or the spawn log could not be opened.
    /// Carries the OS error text.
    SpawnFailed(String),
    /// `flowd-lazy-spawn-dies-silently`: the spawned flowd exited before its
    /// socket answered. `log` is where its stdout and stderr went
    /// ([`spawn_log_path`]); `tail` is the end of that log.
    Exited {
        status: String,
        log: PathBuf,
        tail: String,
    },
    /// The spawn worked but the socket did not answer within `waited`. The
    /// daemon may still be starting; its output is in `log`.
    PollTimedOut { waited: Duration, log: PathBuf },
}

impl SpawnOutcome {
    /// What the caller's refusal should add about this spawn attempt, or
    /// `None` when nothing was attempted that the fixed wording leaves out.
    /// `flowd-lazy-spawn-dies-silently`: a spawned flowd that died used to
    /// leave nothing behind, and the refusal named no reason.
    pub fn refusal_note(&self) -> Option<String> {
        match self {
            SpawnOutcome::AlreadyReachable | SpawnOutcome::Spawned | SpawnOutcome::NoBinary => None,
            SpawnOutcome::PolicyRefused(why) => Some(format!("flowd was not auto-started: {why}")),
            SpawnOutcome::SpawnFailed(why) => {
                Some(format!("flowd could not be auto-started: {why}"))
            }
            SpawnOutcome::Exited { status, log, tail } => Some(format!(
                "the flowd this command auto-started exited ({status}) before its socket \
                 answered; its output is in {}:\n{tail}",
                log.display()
            )),
            SpawnOutcome::PollTimedOut { waited, log } => Some(format!(
                "the flowd this command auto-started did not answer within {}s; its output is \
                 in {}",
                waited.as_secs(),
                log.display()
            )),
        }
    }
}

/// Append [`SpawnOutcome::refusal_note`] to a refusal `message`. When the
/// spawn itself went well but the exchange still failed (a daemon that came
/// up and then died), the note names the spawn log for `socket_path`.
pub fn with_spawn_note(message: String, outcome: &SpawnOutcome, socket_path: &Path) -> String {
    let note = match outcome {
        SpawnOutcome::Spawned => Some(format!(
            "the flowd serving this request was auto-started by this command; its output is in \
             {}",
            spawn_log_path(socket_path).display()
        )),
        other => other.refusal_note(),
    };
    match note {
        Some(note) => format!("{message}\n  {note}"),
        None => message,
    }
}

/// Where an auto-spawned flowd's stdout and stderr go: `<socket>.spawn.log`,
/// beside the socket and its `.lock` file. Appended to, one header line per
/// spawn, so the reason a daemon died outlives the next attempt.
pub fn spawn_log_path(socket_path: &Path) -> PathBuf {
    let mut name = socket_path.as_os_str().to_os_string();
    name.push(".spawn.log");
    PathBuf::from(name)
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
    /// Defeat-run switch, never set outside a test: skip the pre-exec step
    /// that keeps the caller's descriptors out of the daemon. The tests prove
    /// they fail with it set.
    #[doc(hidden)]
    pub inherit_fds_defeat_run: bool,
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
            inherit_fds_defeat_run: false,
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

/// The `ci-exec` preflight: [`ensure_flowd_reachable`], then the fixed refusal
/// (with the spawn note) when the socket still does not answer. Run before a
/// slot or a worktree exists.
pub fn ensure_flowd_or_refuse(socket_path: &Path, caller_command: &str) -> Result<(), String> {
    let spawned = ensure_flowd_reachable(socket_path);
    forge_core::bound::refuse_if_unreachable(socket_path, caller_command)
        .map_err(|message| with_spawn_note(message, &spawned, socket_path))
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
    let log = spawn_log_path(socket_path);
    let mut child =
        match spawn_flowd_detached(binary, config_path, &log, inputs.inherit_fds_defeat_run) {
            Ok(child) => child,
            Err(e) => return SpawnOutcome::SpawnFailed(e),
        };
    match poll_until_reachable(socket_path, inputs.poll_timeout, &mut child) {
        Poll::Reachable => SpawnOutcome::Spawned,
        Poll::Exited(status) => SpawnOutcome::Exited {
            status: status.to_string(),
            tail: log_tail(&log),
            log,
        },
        Poll::TimedOut => SpawnOutcome::PollTimedOut {
            waited: inputs.poll_timeout,
            log,
        },
    }
}

/// The last lines of the spawn log, for the refusal. Bounded so a daemon
/// that printed a lot before dying does not flood the caller.
fn log_tail(log: &Path) -> String {
    const LINES: usize = 20;
    match std::fs::read_to_string(log) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(LINES)..]
                .iter()
                .map(|l| format!("    {l}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Err(e) => format!("    (the log could not be read: {e})"),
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
    forge_uds::connect(socket_path).is_ok()
}

enum Poll {
    Reachable,
    Exited(std::process::ExitStatus),
    TimedOut,
}

/// Poll the socket, watching the spawned `child` too: a daemon that exits
/// before answering is reported at once with its status, never waited out
/// as a timeout. Reaping it here also leaves no `<defunct>` child behind.
fn poll_until_reachable(
    socket_path: &Path,
    timeout: Duration,
    child: &mut std::process::Child,
) -> Poll {
    let deadline = Instant::now() + timeout;
    loop {
        if is_reachable(socket_path) {
            return Poll::Reachable;
        }
        if let Ok(Some(status)) = child.try_wait() {
            // A loser of the bind race exits 0 once another flowd listens:
            // check the socket once more before calling it a death.
            if is_reachable(socket_path) {
                return Poll::Reachable;
            }
            return Poll::Exited(status);
        }
        if Instant::now() >= deadline {
            return Poll::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The spawn wait with `$FLOWD_SPAWN_TIMEOUT_SECS` unset.
const DEFAULT_SPAWN_WAIT_SECS: u64 = 30;

/// How long to poll a freshly-spawned flowd for its socket to become
/// connectable (`lazy-spawn.md` §2: a bounded window). Configurable via
/// `$FLOWD_SPAWN_TIMEOUT_SECS`. The default is far above flowd's startup
/// budget because a loaded host stretches startup past it (`daemon.md` §4.1),
/// and a daemon that dies is reported at once, never waited out.
fn spawn_poll_timeout(value: Option<&str>) -> Duration {
    let secs = value
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SPAWN_WAIT_SECS);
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

/// Spawn `binary --config config_path` detached: stdin from `/dev/null`,
/// stdout and stderr appended to `log`, no other inherited descriptor, and in
/// its own session (and so its own process group) so it
/// outlives the caller's own lifetime and is not signalled by whatever the
/// caller's controlling terminal/job sends to the caller's process group
/// (e.g. a Ctrl-C during the CLI command that triggered the spawn must not
/// also kill the daemon it just started).
///
/// `flowd-lazy-spawn-dies-silently`: stdout and stderr went to `/dev/null`,
/// so every `flowd: refusing to start: ...` a spawned daemon printed was
/// lost, and a daemon that died at startup left no trace. A log that cannot
/// be opened refuses the spawn by name rather than starting a daemon whose
/// death would again be silent.
fn spawn_flowd_detached(
    binary: &Path,
    config_path: &Path,
    log: &Path,
    inherit_fds_defeat_run: bool,
) -> Result<std::process::Child, String> {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let open = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
    };
    let mut out =
        open().map_err(|e| format!("its spawn log {} cannot be opened ({e})", log.display()))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("its spawn log {} cannot be opened ({e})", log.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(
        out,
        "--- lazy spawn at unix {now} by pid {}: {} --config {} ---",
        std::process::id(),
        binary.display(),
        config_path.display()
    );
    let mut command = std::process::Command::new(binary);
    command
        .arg("--config")
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    // `flowd-tenant-isolation-and-merge-lock-leak`: a caller that holds a
    // `flock(1)` lock passes its descriptor to every child. The daemon outlives
    // the caller, so a descriptor it inherited would keep the caller's lock
    // held. Everything above stderr is marked close-on-exec here (marking, not
    // closing, so std's exec-error pipe still reports a failed exec), and
    // `setsid` gives the daemon its own session and process group.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if !inherit_fds_defeat_run {
                forge_core::inherited_fds::mark_inherited_fds_cloexec();
            }
            Ok(())
        });
    }
    command
        .spawn()
        .map_err(|e| format!("{} could not be spawned ({e})", binary.display()))
}

fn resolve_flowd_binary_from(
    flowd_bin: Option<&OsStr>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    forge_core::bound::resolve_flowd_binary(flowd_bin.map(Path::new), path_var)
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
mod spawn_wait_tests {
    use super::*;

    /// `flowd-respawn-and-start-budget`: starts of 20.6 s were recorded on a
    /// loaded developer host, so a 5 s wait refused a daemon that was coming up.
    #[test]
    fn the_default_spawn_wait_outlasts_a_loaded_start_and_stays_overridable() {
        assert_eq!(spawn_poll_timeout(None), Duration::from_secs(30));
        assert_eq!(spawn_poll_timeout(Some("2")), Duration::from_secs(2));
        assert_eq!(spawn_poll_timeout(Some("soon")), Duration::from_secs(30));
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

    /// `flowd-lazy-spawn-dies-silently`: a spawned flowd that refuses to
    /// start is reported as `Exited`, with its own stderr kept in the spawn
    /// log, and the refusal a caller builds names that log and the reason.
    #[test]
    fn a_spawned_flowd_that_dies_at_startup_leaves_its_reason_in_a_named_log() {
        let dir = scratch("dies");
        let socket = dir.join("flowd.sock");
        let config = dir.join("config.yaml");
        std::fs::write(&config, format!("socket: {}\n", socket.display())).unwrap();
        let binary = dir.join("flowd");
        std::fs::write(
            &binary,
            "#!/bin/sh\necho 'flowd: refusing to start: the test said no' >&2\nexit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inputs = SpawnInputs {
            binary: Some(binary),
            profile: None,
            endpoint: None,
            config_path: Ok(config),
            // Long: the exit must be noticed at once, not waited out.
            poll_timeout: std::time::Duration::from_secs(30),
            inherit_fds_defeat_run: false,
        };
        let started = std::time::Instant::now();
        let outcome = ensure_flowd_reachable_with(&socket, &inputs);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "a dead daemon was waited out as a timeout"
        );
        let SpawnOutcome::Exited { status, log, tail } = &outcome else {
            panic!("expected Exited, got {outcome:?}");
        };
        assert_eq!(log, &spawn_log_path(&socket));
        assert!(status.contains('1'), "{status}");
        assert!(tail.contains("the test said no"), "{tail}");
        let text = std::fs::read_to_string(log).unwrap();
        assert!(
            text.contains("refusing to start: the test said no"),
            "{text}"
        );

        let refusal = with_spawn_note(
            "flowd is not running or not reachable at x".to_string(),
            &outcome,
            &socket,
        );
        assert!(
            refusal.starts_with("flowd is not running or not reachable at x"),
            "{refusal}"
        );
        assert!(refusal.contains(&log.display().to_string()), "{refusal}");
        assert!(refusal.contains("the test said no"), "{refusal}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon that came up and then dropped the exchange: the refusal still
    /// names the spawn log, since that is where its last words went.
    #[test]
    fn a_refusal_after_a_successful_spawn_names_the_spawn_log() {
        let socket = Path::new("sockdir/flowd.sock");
        let note = with_spawn_note(
            "flowd protocol error: failed to fill whole buffer".to_string(),
            &SpawnOutcome::Spawned,
            socket,
        );
        assert!(note.contains("sockdir/flowd.sock.spawn.log"), "{note}");
        let untouched = with_spawn_note(
            "flowd protocol error".to_string(),
            &SpawnOutcome::AlreadyReachable,
            socket,
        );
        assert_eq!(untouched, "flowd protocol error");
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
            inherit_fds_defeat_run: false,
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
