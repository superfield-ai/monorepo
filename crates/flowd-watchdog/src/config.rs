//! The watchdog's own small configuration: three paths and the timings.
//!
//! Read from an optional JSON file (`--config <path>`) with every key
//! defaulted, then overridden by flags. Defaults sit beside flowd's own
//! paths so a protected install needs no configuration at all:
//!
//! | key | default | why |
//! |---|---|---|
//! | `socket` | `/run/flowd/flowd-watchdog.sock` | beside flowd's socket; flowd derives it from its own `socket:` |
//! | `token` | `/run/flowd/flowd-watchdog.token` | the renewal credential; written by the watchdog, readable by flowd, never mounted into a container |
//! | `registry` | `/var/lib/flowd/watchdog/registry.json` | durable across both daemons' restarts |

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_SOCKET: &str = "/run/flowd/flowd-watchdog.sock";
pub const DEFAULT_TOKEN: &str = "/run/flowd/flowd-watchdog.token";
pub const DEFAULT_REGISTRY: &str = "/var/lib/flowd/watchdog/registry.json";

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

impl Default for WatchdogConfig {
    fn default() -> Self {
        WatchdogConfig {
            socket: PathBuf::from(DEFAULT_SOCKET),
            token: PathBuf::from(DEFAULT_TOKEN),
            registry: PathBuf::from(DEFAULT_REGISTRY),
            tick_millis: 250,
            grace_secs: 5,
            confirm_secs: 5,
        }
    }
}

impl WatchdogConfig {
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
    /// (`socket:` in `/etc/flowd/config.yaml`): the watchdog's files are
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
    fn defaults_sit_beside_flowd() {
        let (sock, token) = WatchdogConfig::beside_flowd_socket(Path::new("/run/flowd/flowd.sock"));
        assert_eq!(sock, PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(token, PathBuf::from(DEFAULT_TOKEN));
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
