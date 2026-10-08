//! Where a vendor's CLI login comes from (`workctl-credential-config`).
//!
//! The owner's direction on 8 October 2026: credential management gets a
//! workctl default file, and properly it comes from a credential manager
//! (CCSD, HashiCorp Vault). This module is the file and the source
//! abstraction. `workctl-credential-manager` adds the manager kinds; the
//! file format already leaves room for them (`kind:`), and an unknown kind
//! is refused by name rather than silently read as a file.
//!
//! Resolution order for a vendor with a login profile, first match wins:
//!
//! 1. The vendor's entry under `credentials:` in
//!    `${XDG_CONFIG_HOME:-~/.config}/workctl/config.yaml`.
//! 2. The vendor CLI's own environment: for `claude`,
//!    `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set.
//! 3. The vendor CLI's default: for `claude`, `~/.claude/.credentials.json`.
//!
//! Every resolution carries a `chosen_by` note naming which of the three
//! answered and, for the first, which file, so a refusal can say what it
//! tried and what chose it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Where the default config file sits, relative to `$XDG_CONFIG_HOME`.
pub const CONFIG_RELATIVE: &str = "workctl/config.yaml";

/// The file name the claude CLI keeps its OAuth login in, inside its config
/// directory (`$CLAUDE_CONFIG_DIR`, default `~/.claude`).
pub const CLAUDE_CREDENTIALS_FILE: &str = ".credentials.json";

/// The variable the claude CLI reads its config directory from.
pub const CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// One place a login can come from. `File` is the only kind built here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// A credential file on this host, by absolute path (a leading `~` is
    /// expanded against `$HOME` when the entry is read).
    File { path: PathBuf },
}

impl CredentialSource {
    pub fn kind(&self) -> &'static str {
        match self {
            CredentialSource::File { .. } => "file",
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            CredentialSource::File { path } => path,
        }
    }
}

/// The parsed `credentials:` section plus where it was read from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CredentialConfig {
    /// The config file this came from, or the path that would have been
    /// read when it does not exist. `None` only when no config location can
    /// be worked out at all (no `$HOME`, no absolute `$XDG_CONFIG_HOME`).
    pub path: Option<PathBuf>,
    /// Per-vendor sources, by vendor id.
    pub vendors: BTreeMap<String, CredentialSource>,
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    credentials: BTreeMap<String, SourceEntry>,
}

#[derive(Deserialize)]
struct SourceEntry {
    kind: String,
    #[serde(default)]
    path: Option<String>,
}

/// Where the default config file lives for this environment, by the XDG
/// rules `forge_core::config::global_config_path` applies to forgectl's own
/// file: an absolute `$XDG_CONFIG_HOME` wins, else `$HOME/.config`.
pub fn default_config_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = env("XDG_CONFIG_HOME") {
        let path = Path::new(&xdg);
        if path.is_absolute() {
            return Some(path.join(CONFIG_RELATIVE));
        }
    }
    let home = env("HOME")?;
    let home = Path::new(&home);
    if !home.is_absolute() {
        return None;
    }
    Some(home.join(".config").join(CONFIG_RELATIVE))
}

/// Parse the config file's text. `at` is only for messages and `~`
/// expansion. Unknown kinds are refused by name.
pub fn parse_config(
    text: &str,
    at: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<CredentialConfig, String> {
    let where_ = at
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "workctl config".to_string());
    let file: ConfigFile = serde_saphyr::from_str(text)
        .map_err(|e| format!("{where_}: not valid workctl config: {e}"))?;
    let mut vendors = BTreeMap::new();
    for (vendor, entry) in file.credentials {
        let source = match entry.kind.as_str() {
            "file" => {
                let raw = entry.path.ok_or_else(|| {
                    format!("{where_}: credentials.{vendor}: kind file needs a path")
                })?;
                CredentialSource::File {
                    path: expand_home(&raw, env).ok_or_else(|| {
                        format!(
                            "{where_}: credentials.{vendor}: path {raw:?} starts with ~ but HOME is not set"
                        )
                    })?,
                }
            }
            other => {
                return Err(format!(
                    "{where_}: credentials.{vendor}: unknown credential source kind {other:?}. \
                     Known kinds: file. A credential-manager kind is not available in this build."
                ))
            }
        };
        vendors.insert(vendor, source);
    }
    Ok(CredentialConfig {
        path: at.map(Path::to_path_buf),
        vendors,
    })
}

fn expand_home(raw: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if raw == "~" {
        return env("HOME").map(PathBuf::from);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return env("HOME").map(|h| Path::new(&h).join(rest));
    }
    Some(PathBuf::from(raw))
}

/// Read the default config file. A missing file is an empty config that
/// still remembers its path, so a later refusal can name the file that
/// *would* have chosen a source. A file that exists but does not parse, or
/// names an unknown kind, is an error: silently ignoring it would run the
/// agent on a login the operator did not choose.
pub fn load_default(env: &dyn Fn(&str) -> Option<String>) -> Result<CredentialConfig, String> {
    let Some(path) = default_config_path(env) else {
        return Ok(CredentialConfig::default());
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_config(&text, Some(&path), env),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CredentialConfig {
            path: Some(path),
            vendors: BTreeMap::new(),
        }),
        Err(e) => Err(format!("cannot read {}: {}", path.display(), e)),
    }
}

/// A vendor's login, resolved: the host file to check and mount, and what
/// the agent inside the sandbox must be told so it reads the same file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    pub source: CredentialSource,
    /// Which of the three resolution steps answered, for messages.
    pub chosen_by: String,
    /// Environment the agent needs so its own lookup lands on the mounted
    /// file — for `claude`, `CLAUDE_CONFIG_DIR` pointing at the directory
    /// the credential file is mounted under.
    pub container_env: Vec<(String, String)>,
}

/// Resolve the login for `vendor_id` from the config and the environment.
/// `None` for a vendor with no login profile.
pub fn resolve(
    vendor_id: &str,
    config: &CredentialConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<ResolvedCredential>, String> {
    if vendor_id != "claude" {
        return Ok(None);
    }
    let config_file = config
        .path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/workctl/config.yaml".to_string());
    let mount_dir = format!("{}/.claude", forge_sandbox::LOGIN_HOME);
    let container_env = vec![(CLAUDE_CONFIG_DIR.to_string(), mount_dir)];
    if let Some(source) = config.vendors.get(vendor_id) {
        return Ok(Some(ResolvedCredential {
            source: source.clone(),
            chosen_by: format!("credentials.{vendor_id} in {config_file}"),
            container_env,
        }));
    }
    if let Some(dir) = env(CLAUDE_CONFIG_DIR).filter(|d| !d.is_empty()) {
        return Ok(Some(ResolvedCredential {
            source: CredentialSource::File {
                path: Path::new(&dir).join(CLAUDE_CREDENTIALS_FILE),
            },
            chosen_by: format!(
                "${CLAUDE_CONFIG_DIR} (no credentials.{vendor_id} entry in {config_file})"
            ),
            container_env,
        }));
    }
    let home = env("HOME").ok_or_else(|| {
        format!(
            "{vendor_id} login cannot be located: no credentials.{vendor_id} entry in {config_file}, \
             ${CLAUDE_CONFIG_DIR} is unset and HOME is not set"
        )
    })?;
    Ok(Some(ResolvedCredential {
        source: CredentialSource::File {
            path: Path::new(&home)
                .join(".claude")
                .join(CLAUDE_CREDENTIALS_FILE),
        },
        chosen_by: format!(
            "the claude CLI default ~/.claude (no credentials.{vendor_id} entry in {config_file}, \
             ${CLAUDE_CONFIG_DIR} unset)"
        ),
        container_env,
    }))
}

/// The login profile for `vendor_id` with its credential source resolved
/// from the default config file and `env` — what workctl checks before work
/// and mounts into the sandbox. `None` for a vendor with no profile.
pub fn auth_profile_for(
    vendor_id: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<forge_sandbox::AuthProfile>, String> {
    let config = load_default(env)?;
    auth_profile_with(vendor_id, &config, env)
}

/// [`auth_profile_for`] against an already-loaded config.
pub fn auth_profile_with(
    vendor_id: &str,
    config: &CredentialConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<forge_sandbox::AuthProfile>, String> {
    let Some(mut profile) = crate::presets::auth_profile(vendor_id) else {
        return Ok(None);
    };
    let Some(resolved) = resolve(vendor_id, config, env)? else {
        return Ok(Some(profile));
    };
    profile.host_credential_files = vec![resolved.source.path().to_path_buf()];
    profile.container_env = resolved.container_env;
    profile.source_note = format!(
        "source kind {} chosen by {}",
        resolved.source.kind(),
        resolved.chosen_by
    );
    Ok(Some(profile))
}

/// The real process environment, as the `env` closure these functions take.
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn default_config_path_follows_xdg_then_home() {
        let env = env_of(&[("HOME", "/home/u")]);
        assert_eq!(
            default_config_path(&env),
            Some(PathBuf::from("/home/u/.config/workctl/config.yaml"))
        );
        let env = env_of(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", "/xdg")]);
        assert_eq!(
            default_config_path(&env),
            Some(PathBuf::from("/xdg/workctl/config.yaml"))
        );
        // A relative XDG_CONFIG_HOME is ignored, as forgectl's own config does.
        let env = env_of(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", "rel")]);
        assert_eq!(
            default_config_path(&env),
            Some(PathBuf::from("/home/u/.config/workctl/config.yaml"))
        );
        assert_eq!(default_config_path(&env_of(&[])), None);
    }

    #[test]
    fn a_config_entry_wins_over_the_environment_and_names_the_file() {
        let env = env_of(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/elsewhere")]);
        let cfg = parse_config(
            "credentials:\n  claude:\n    kind: file\n    path: ~/logins/claude.json\n",
            Some(Path::new("/home/u/.config/workctl/config.yaml")),
            &env,
        )
        .unwrap();
        let r = resolve("claude", &cfg, &env).unwrap().unwrap();
        assert_eq!(
            r.source,
            CredentialSource::File {
                path: "/home/u/logins/claude.json".into()
            }
        );
        assert!(
            r.chosen_by
                .contains("credentials.claude in /home/u/.config/workctl/config.yaml"),
            "{}",
            r.chosen_by
        );
        assert_eq!(
            r.container_env,
            vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                format!("{}/.claude", forge_sandbox::LOGIN_HOME)
            )]
        );
    }

    #[test]
    fn claude_config_dir_is_used_when_the_config_has_no_entry() {
        let env = env_of(&[
            ("HOME", "/home/u"),
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude-work"),
        ]);
        let cfg = CredentialConfig {
            path: Some("/home/u/.config/workctl/config.yaml".into()),
            vendors: BTreeMap::new(),
        };
        let r = resolve("claude", &cfg, &env).unwrap().unwrap();
        assert_eq!(
            r.source.path(),
            Path::new("/home/u/.claude-work/.credentials.json")
        );
        assert!(
            r.chosen_by.starts_with("$CLAUDE_CONFIG_DIR"),
            "{}",
            r.chosen_by
        );
        assert!(
            r.chosen_by.contains("/home/u/.config/workctl/config.yaml"),
            "{}",
            r.chosen_by
        );
    }

    #[test]
    fn the_home_default_matches_the_claude_cli() {
        let env = env_of(&[("HOME", "/home/u")]);
        let r = resolve("claude", &CredentialConfig::default(), &env)
            .unwrap()
            .unwrap();
        assert_eq!(
            r.source.path(),
            Path::new("/home/u/.claude/.credentials.json")
        );
        assert!(
            r.chosen_by.contains("claude CLI default"),
            "{}",
            r.chosen_by
        );
    }

    #[test]
    fn an_unknown_kind_is_refused_by_name() {
        let env = env_of(&[("HOME", "/home/u")]);
        let err = parse_config(
            "credentials:\n  claude:\n    kind: vault\n    path: secret/claude\n",
            Some(Path::new("/cfg/workctl/config.yaml")),
            &env,
        )
        .unwrap_err();
        assert!(
            err.contains("unknown credential source kind \"vault\""),
            "{err}"
        );
        assert!(err.contains("credentials.claude"), "{err}");
        assert!(err.contains("/cfg/workctl/config.yaml"), "{err}");
        let err =
            parse_config("credentials:\n  claude:\n    kind: file\n", None, &env).unwrap_err();
        assert!(err.contains("needs a path"), "{err}");
    }

    #[test]
    fn a_vendor_without_a_profile_resolves_to_nothing() {
        let env = env_of(&[("HOME", "/home/u")]);
        assert_eq!(
            resolve("codex", &CredentialConfig::default(), &env).unwrap(),
            None
        );
        assert!(
            auth_profile_with("codex", &CredentialConfig::default(), &env)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_resolved_profile_carries_the_host_file_env_and_source_note() {
        let env = env_of(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/cfgdir")]);
        let p = auth_profile_with("claude", &CredentialConfig::default(), &env)
            .unwrap()
            .unwrap();
        assert_eq!(
            p.host_credential_files,
            vec![PathBuf::from("/cfgdir/.credentials.json")]
        );
        assert_eq!(
            p.credential_paths,
            vec![".claude/.credentials.json".to_string()]
        );
        assert_eq!(p.container_env[0].0, "CLAUDE_CONFIG_DIR");
        assert!(
            p.source_note
                .contains("source kind file chosen by $CLAUDE_CONFIG_DIR"),
            "{}",
            p.source_note
        );
    }

    #[test]
    fn load_default_reads_the_file_and_treats_a_missing_one_as_empty() {
        let root = std::env::temp_dir().join(format!("forge-agent-credcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("workctl")).unwrap();
        let xdg = root.display().to_string();
        let env = env_of(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", xdg.as_str())]);
        let missing = load_default(&env).unwrap();
        assert_eq!(missing.path, Some(root.join("workctl/config.yaml")));
        assert!(missing.vendors.is_empty());
        std::fs::write(
            root.join("workctl/config.yaml"),
            "credentials:\n  claude:\n    kind: file\n    path: /logins/c.json\n",
        )
        .unwrap();
        let loaded = load_default(&env).unwrap();
        assert_eq!(loaded.vendors["claude"].path(), Path::new("/logins/c.json"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
