//! flowd's default path layout (`flowd-xdg-default-paths`), shared by the
//! daemon, `forgectl` and lazy-spawn. Re-exported from [`crate::config`].

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Every path flowd and its clients default to, in one place, so the daemon,
/// `forgectl` and lazy-spawn cannot drift (`flowd-xdg-default-paths`).
///
/// The default is the *same-user* layout ([`FlowdLayout::user`]): superfield
/// tooling runs as the invoking user, in that user's namespaces, and root is
/// only ever an explicit opt-in. The system tree ([`FlowdLayout::system`]) is
/// what the `protected` install profile uses, and nothing else falls back to
/// it: an operator gets it by passing `--config` at a system config whose
/// `profile: protected` names why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowdLayout {
    pub config: PathBuf,
    pub policy: PathBuf,
    pub socket: PathBuf,
    pub run_root: PathBuf,
    pub cache_root: PathBuf,
    pub log_root: PathBuf,
    pub repos_root: PathBuf,
    pub context_root: PathBuf,
    pub durable_root: PathBuf,
}

/// Why no flowd path could be defaulted: no absolute `HOME` and no XDG
/// directory to stand in for it. Callers refuse with exactly this.
pub const NO_USER_LAYOUT_REFUSAL: &str =
    "no HOME or XDG directories to put flowd's files under; pass --config <file> (or set FLOWD_CONFIG)";

/// The four XDG base directories and `HOME`, as read from an environment.
/// Plain data so [`FlowdLayout::user`] stays pure and testable without
/// touching the process environment.
#[derive(Debug, Clone, Default)]
pub struct XdgEnv<'a> {
    pub config_home: Option<&'a OsStr>,
    pub runtime_dir: Option<&'a OsStr>,
    pub cache_home: Option<&'a OsStr>,
    pub state_home: Option<&'a OsStr>,
    pub home: Option<&'a OsStr>,
}

/// An XDG variable's value when the spec lets it count: set, non-empty and
/// absolute. A relative value is ignored, as the spec requires.
fn xdg_dir(value: Option<&OsStr>) -> Option<PathBuf> {
    let value = value.filter(|v| !v.is_empty())?;
    let path = Path::new(value);
    path.is_absolute().then(|| path.to_path_buf())
}

impl FlowdLayout {
    /// The same-user layout. `None` when neither the needed XDG variable nor
    /// an absolute `HOME` is available — there is then no user tree to put
    /// anything under, and the caller must name a config explicitly rather
    /// than be quietly handed the system tree.
    ///
    /// - config, policy: `$XDG_CONFIG_HOME/flowd/` (default `~/.config/flowd/`)
    /// - socket, run records: `$XDG_RUNTIME_DIR/flowd/`; with no
    ///   `XDG_RUNTIME_DIR` the spec leaves the fallback to the application,
    ///   and flowd uses `$XDG_STATE_HOME/flowd/run/` so it never leaves `HOME`
    /// - cache: `$XDG_CACHE_HOME/flowd/` (default `~/.cache/flowd/`)
    /// - logs, repos, context, durable: `$XDG_STATE_HOME/flowd/` (default
    ///   `~/.local/state/flowd/`)
    pub fn user(env: &XdgEnv<'_>) -> Option<Self> {
        let home = xdg_dir(env.home);
        let under_home = |rel: &str| home.as_ref().map(|h| h.join(rel));
        let config_home = xdg_dir(env.config_home).or_else(|| under_home(".config"))?;
        let cache_home = xdg_dir(env.cache_home).or_else(|| under_home(".cache"))?;
        let state_home = xdg_dir(env.state_home).or_else(|| under_home(".local/state"))?;
        let config_dir = config_home.join("flowd");
        let state_dir = state_home.join("flowd");
        let runtime_dir = xdg_dir(env.runtime_dir)
            .map(|dir| dir.join("flowd"))
            .unwrap_or_else(|| state_dir.join("run"));
        let layout = Self {
            config: config_dir.join("config.yaml"),
            policy: config_dir.join("policy.yaml"),
            socket: runtime_dir.join("flowd.sock"),
            run_root: runtime_dir.join("runs"),
            cache_root: cache_home.join("flowd"),
            log_root: state_dir.join("log"),
            repos_root: state_dir.join("repos"),
            context_root: state_dir.join("context"),
            durable_root: state_dir.join("durable"),
        };
        // `workctl-flowd-tests-never-touch-real-home`: under a test run, a
        // layout that reaches the operator's live flowd tree panics here, in
        // the test process and in any flowd it spawned.
        for path in [
            &layout.config,
            &layout.policy,
            &layout.socket,
            &layout.run_root,
            &layout.log_root,
            &layout.repos_root,
            &layout.context_root,
            &layout.durable_root,
        ] {
            crate::test_home::guard_path(path);
        }
        Some(layout)
    }

    /// The system tree of a `protected` install (`docs/technical/daemon.md`
    /// §9). Never a fallback: only `profile: protected` reaches it.
    pub fn system() -> Self {
        Self {
            config: PathBuf::from("/etc/flowd/config.yaml"),
            policy: PathBuf::from("/etc/flowd/policy.yaml"),
            socket: PathBuf::from("/run/flowd/flowd.sock"),
            run_root: PathBuf::from("/run/flowd/runs"),
            cache_root: PathBuf::from("/var/lib/flowd/cache"),
            log_root: PathBuf::from("/var/log/flowd"),
            repos_root: PathBuf::from("/var/lib/flowd/repos"),
            context_root: PathBuf::from("/var/lib/flowd/context"),
            durable_root: PathBuf::from("/var/lib/flowd/durable"),
        }
    }

    /// [`FlowdLayout::user_from_process`], or the refusal that names why
    /// there is none. Never the system tree: that is reached only by an
    /// explicit `--config`/`FLOWD_CONFIG` or `profile: protected`.
    pub fn user_from_process_or_refuse() -> Result<Self, String> {
        Self::user_from_process().ok_or_else(|| NO_USER_LAYOUT_REFUSAL.to_string())
    }

    /// [`FlowdLayout::user`] read from this process's environment.
    pub fn user_from_process() -> Option<Self> {
        let config_home = std::env::var_os("XDG_CONFIG_HOME");
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        let cache_home = std::env::var_os("XDG_CACHE_HOME");
        let state_home = std::env::var_os("XDG_STATE_HOME");
        let home = std::env::var_os("HOME");
        Self::user(&XdgEnv {
            config_home: config_home.as_deref(),
            runtime_dir: runtime_dir.as_deref(),
            cache_home: cache_home.as_deref(),
            state_home: state_home.as_deref(),
            home: home.as_deref(),
        })
    }
}
