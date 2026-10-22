//! The watchdog's own small configuration: three paths and the timings.
//!
//! Read from an optional JSON file (`--config <path>`) with every key
//! defaulted, then overridden by flags. Defaults sit beside flowd's own
//! same-user paths (`forge_core::config::FlowdLayout::user`,
//! `ctl-unprivileged-by-default`), so the default install needs no
//! configuration at all:
//!
//! | key | default | why |
//! |---|---|---|
//! | `socket` | `flowd-watchdog.sock` beside flowd's socket | flowd derives it from its own `socket:` |
//! | `token` | `flowd-watchdog.token` beside it | the renewal credential; written by the watchdog, readable by flowd, never mounted into a container |
//! | `registry` | `<durable_root>/watchdog/registry.json` | durable across both daemons' restarts; the same registry flowd's in-process fallback uses |
//!
//! `--system` starts from the system install's paths instead
//! (`docs/technical/daemon.md` §9.0), which the system unit also names
//! explicitly. With no `HOME` or XDG directory and no `--system`, there is
//! no default and the watchdog refuses by name.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Why no default path exists: no absolute `HOME` and no XDG directory.
pub const NO_USER_LAYOUT_REFUSAL: &str =
    "no HOME or XDG directories to put the watchdog's files under; pass --system for the system install";

/// The system install's paths (`--system`, `daemon.md` §9.0). Never a default.
pub const SYSTEM_SOCKET: &str = "/run/flowd/flowd-watchdog.sock";
pub const SYSTEM_TOKEN: &str = "/run/flowd/flowd-watchdog.token";
pub const SYSTEM_REGISTRY: &str = "/var/lib/flowd/watchdog/registry.json";

/// The socket file name the watchdog uses beside flowd's socket.
pub const SOCKET_FILE_NAME: &str = "flowd-watchdog.sock";
/// The token file name the watchdog writes beside its socket.
pub const TOKEN_FILE_NAME: &str = "flowd-watchdog.token";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct WatchdogConfig {
    pub socket: PathBuf,
    pub token: PathBuf,
    pub registry: PathBuf,
    /// Seconds between enforcement ticks (detect budget ≈ this + docker).
    pub tick_millis: u64,
    /// Graceful stop budget before the force kill (`docker stop -t`).
    pub grace_secs: u64,
    /// How long after the force kill absence must be confirmed.
    pub confirm_secs: u64,
}

/// The same-user defaults ([`WatchdogConfig::user`]); with no user layout the
/// three paths are empty and [`WatchdogConfig::require_paths`] refuses.
impl Default for WatchdogConfig {
    fn default() -> Self {
        WatchdogConfig::user().unwrap_or_else(|_| {
            WatchdogConfig::with_paths(PathBuf::new(), PathBuf::new(), PathBuf::new())
        })
    }
}

impl WatchdogConfig {
    fn with_paths(socket: PathBuf, token: PathBuf, registry: PathBuf) -> Self {
        WatchdogConfig {
            socket,
            token,
            registry,
            tick_millis: 250,
            grace_secs: 5,
            confirm_secs: 5,
        }
    }

    /// Beside flowd's same-user socket and durable root, resolved the way
    /// `forge_core::config::FlowdLayout::user` resolves them (this crate
    /// links no forge-core; a test holds the two equal).
    pub fn user() -> Result<Self, String> {
        let var = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let state_home = var("XDG_STATE_HOME")
            .or_else(|| var("HOME").map(|h| h.join(".local/state")))
            .ok_or_else(|| NO_USER_LAYOUT_REFUSAL.to_string())?;
        let state_dir = state_home.join("flowd");
        let runtime_dir = var("XDG_RUNTIME_DIR")
            .map(|d| d.join("flowd"))
            .unwrap_or_else(|| state_dir.join("run"));
        let (socket, token) = Self::beside_flowd_socket(&runtime_dir.join("flowd.sock"));
        let registry = state_dir.join("durable/watchdog/registry.json");
        Ok(Self::with_paths(socket, token, registry))
    }

    /// The system install's paths; reached only by `--system`.
    pub fn system() -> Self {
        Self::with_paths(
            PathBuf::from(SYSTEM_SOCKET),
            PathBuf::from(SYSTEM_TOKEN),
            PathBuf::from(SYSTEM_REGISTRY),
        )
    }

    /// Refuse a config left with no socket, token or registry: no user
    /// layout to default from and nothing named instead.
    pub fn require_paths(self) -> Result<Self, String> {
        if [&self.socket, &self.token, &self.registry]
            .iter()
            .any(|p| p.as_os_str().is_empty())
        {
            return Err(format!(
                "{NO_USER_LAYOUT_REFUSAL}; or pass --socket, --token and --registry"
            ));
        }
        Ok(self)
    }

    /// Parse the JSON config at `path`; a missing file is the defaults.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("watchdog config {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("watchdog config {}: {e}", path.display())),
        }
    }

    /// The socket and token paths flowd derives from *its own* socket path
    /// (`socket:` in flowd's `config.yaml`): the watchdog's files are
    /// its siblings, so neither daemon needs to be told about the other.
    pub fn beside_flowd_socket(flowd_socket: &Path) -> (PathBuf, PathBuf) {
        (
            flowd_socket.with_file_name(SOCKET_FILE_NAME),
            flowd_socket.with_file_name(TOKEN_FILE_NAME),
        )
    }

    /// Apply `--socket`, `--token`, `--registry` style overrides.
    pub fn apply_args<I: IntoIterator<Item = String>>(mut self, args: I) -> Result<Self, String> {
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let value = |args: &mut I::IntoIter| {
                args.next()
                    .ok_or_else(|| format!("flowd-watchdog: {flag} needs a value"))
            };
            match flag.as_str() {
                "--socket" => self.socket = PathBuf::from(value(&mut args)?),
                "--token" => self.token = PathBuf::from(value(&mut args)?),
                "--registry" => self.registry = PathBuf::from(value(&mut args)?),
                "--grace-secs" => self.grace_secs = parse_u64(&flag, &value(&mut args)?)?,
                "--confirm-secs" => self.confirm_secs = parse_u64(&flag, &value(&mut args)?)?,
                "--tick-millis" => self.tick_millis = parse_u64(&flag, &value(&mut args)?)?,
                "--config" => {
                    let _ = value(&mut args)?;
                }
                // Chooses the base config before this runs (`main.rs`).
                "--system" => {}
                other => return Err(format!("flowd-watchdog: unknown flag {other}")),
            }
        }
        Ok(self)
    }
}

fn parse_u64(flag: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|e| format!("flowd-watchdog: {flag} {raw}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_paths_sit_beside_the_system_flowd() {
        let (sock, token) = WatchdogConfig::beside_flowd_socket(Path::new("/run/flowd/flowd.sock"));
        assert_eq!(sock, PathBuf::from(SYSTEM_SOCKET));
        assert_eq!(token, PathBuf::from(SYSTEM_TOKEN));
        assert_eq!(
            WatchdogConfig::system().socket,
            PathBuf::from(SYSTEM_SOCKET)
        );
    }

    /// `ctl-unprivileged-by-default`: with no flag the watchdog's files sit
    /// beside the same-user flowd, under HOME, never the system tree.
    #[test]
    fn defaults_sit_beside_the_same_user_flowd() {
        let layout = forge_core::config::FlowdLayout::user_from_process().unwrap();
        let cfg = WatchdogConfig::default().require_paths().unwrap();
        assert_eq!(cfg.socket, layout.socket.with_file_name(SOCKET_FILE_NAME));
        assert_eq!(cfg.token, layout.socket.with_file_name(TOKEN_FILE_NAME));
        assert_eq!(
            cfg.registry,
            layout.durable_root.join("watchdog/registry.json")
        );
        for path in [&cfg.socket, &cfg.token, &cfg.registry] {
            assert!(
                !path.starts_with("/run") && !path.starts_with("/var"),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn a_config_with_no_paths_is_refused_by_name() {
        let empty = WatchdogConfig::with_paths(PathBuf::new(), PathBuf::new(), PathBuf::new());
        let err = empty.require_paths().unwrap_err();
        assert!(err.contains("no HOME or XDG directories"), "{err}");
    }

    #[test]
    fn flags_override_file_and_unknown_keys_refuse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wd.json");
        std::fs::write(&path, r#"{"grace_secs": 1}"#).unwrap();
        let cfg = WatchdogConfig::load(&path)
            .unwrap()
            .apply_args(["--socket".to_string(), "/tmp/x.sock".to_string()])
            .unwrap();
        assert_eq!(cfg.grace_secs, 1);
        assert_eq!(cfg.socket, PathBuf::from("/tmp/x.sock"));
        std::fs::write(&path, r#"{"nope": 1}"#).unwrap();
        assert!(WatchdogConfig::load(&path).is_err());
        assert!(WatchdogConfig::default()
            .apply_args(["--bogus".to_string()])
            .is_err());
    }
}
