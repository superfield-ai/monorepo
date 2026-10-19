//! Where a vendor's CLI login comes from (`workctl-credential-config`,
//! `workctl-credential-manager`).
//!
//! The owner's direction on 8 October 2026: credential management gets a
//! workctl default file, and properly it comes from a credential manager
//! (CCSD, HashiCorp Vault). The decision record is
//! `docs/technical/credential-sources.md`; this module is its implementation.
//!
//! Resolution order for a vendor with a login profile, first match wins:
//!
//! 1. The vendor's entry under `credentials:` in
//!    `${XDG_CONFIG_HOME:-~/.config}/workctl/config.yaml`.
//! 2. The vendor CLI's own environment: for `claude`,
//!    `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set.
//! 3. The vendor CLI's default: for `claude`, `~/.claude/.credentials.json`.
//!
//! A source has a `kind`. `file` names a file already on the host. `vault`
//! and `ccsd` name a credential manager: the login is fetched for one run,
//! written only into that run's confined login directory with owner-only
//! permissions, and removed when the run's [`FetchedLogin`] drops. It is
//! never written under the host HOME. A manager that is unreachable or
//! refuses stops the run before any agent is spawned, naming the source.
//! An unknown kind is refused by name.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub use crate::vault::{VaultAuth, VaultSource};

/// Where the default config file sits, relative to `$XDG_CONFIG_HOME`.
pub const CONFIG_RELATIVE: &str = "workctl/config.yaml";

/// The file name the claude CLI keeps its OAuth login in, inside its config
/// directory (`$CLAUDE_CONFIG_DIR`, default `~/.claude`).
pub const CLAUDE_CREDENTIALS_FILE: &str = ".credentials.json";

/// The variable the claude CLI reads its config directory from.
pub const CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// The file the codex CLI keeps its ChatGPT login in, inside `$CODEX_HOME`.
pub const CODEX_AUTH_FILE: &str = "auth.json";

/// The variable the codex CLI reads its home directory from.
pub const CODEX_HOME: &str = "CODEX_HOME";

/// A CCSD daemon as the holder of a vendor login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcsdSource {
    /// The daemon's pathname socket.
    pub socket: PathBuf,
    /// The secret's name in the daemon's store.
    pub secret: String,
}

impl CcsdSource {
    pub fn describe(&self) -> String {
        format!("ccsd {} secret {}", self.socket.display(), self.secret)
    }
}

/// One place a login can come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// A credential file on this host, by absolute path (a leading `~` is
    /// expanded against `$HOME` when the entry is read).
    File { path: PathBuf },
    /// One KV v2 field in a HashiCorp Vault compatible server.
    Vault(VaultSource),
    /// A secret held by the CCSD daemon.
    Ccsd(CcsdSource),
}

impl CredentialSource {
    pub fn kind(&self) -> &'static str {
        match self {
            CredentialSource::File { .. } => "file",
            CredentialSource::Vault(_) => "vault",
            CredentialSource::Ccsd(_) => "ccsd",
        }
    }

    /// The host file for a `file` source; a manager source has none until it
    /// is fetched for a run.
    pub fn host_file(&self) -> Option<&Path> {
        match self {
            CredentialSource::File { path } => Some(path),
            _ => None,
        }
    }

    /// Whether this source holds the login outside the host and releases it
    /// per run — which is what requires a confined run to receive it.
    pub fn is_managed(&self) -> bool {
        !matches!(self, CredentialSource::File { .. })
    }

    pub fn describe(&self) -> String {
        match self {
            CredentialSource::File { path } => format!("file {}", path.display()),
            CredentialSource::Vault(v) => v.describe(),
            CredentialSource::Ccsd(c) => c.describe(),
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
    // vault
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    mount: Option<String>,
    #[serde(default)]
    field: Option<String>,
    #[serde(default)]
    auth: Option<AuthEntry>,
    #[serde(default)]
    ca_file: Option<String>,
    // ccsd
    #[serde(default)]
    socket: Option<String>,
    #[serde(default)]
    secret: Option<String>,
}

#[derive(Deserialize)]
struct AuthEntry {
    method: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    token_env: Option<String>,
    #[serde(default)]
    mount: Option<String>,
    #[serde(default)]
    role_id: Option<String>,
    #[serde(default)]
    secret_id: Option<String>,
    #[serde(default)]
    secret_id_env: Option<String>,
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
        let at_entry = format!("{where_}: credentials.{vendor}");
        let need = |field: &str, value: &Option<String>| -> Result<String, String> {
            value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("{at_entry}: kind {} needs {field}", entry.kind))
        };
        let source = match entry.kind.as_str() {
            "file" => {
                let raw = need("a path", &entry.path)?;
                CredentialSource::File {
                    path: expand_home(&raw, env).ok_or_else(|| {
                        format!("{at_entry}: path {raw:?} starts with ~ but HOME is not set")
                    })?,
                }
            }
            "vault" => {
                let address = need("an address (http:// or https://)", &entry.address)?;
                if !(address.starts_with("http://") || address.starts_with("https://")) {
                    return Err(format!("{at_entry}: address {address:?} must start with http:// or https://"));
                }
                let auth = match &entry.auth {
                    None => VaultAuth::Token { token: None, token_env: None },
                    Some(a) => match a.method.as_str() {
                        "token" => VaultAuth::Token {
                            token: a.token.clone(),
                            token_env: a.token_env.clone(),
                        },
                        "approle" => VaultAuth::AppRole {
                            mount: a.mount.clone().unwrap_or_else(|| "approle".to_string()),
                            role_id: a
                                .role_id
                                .clone()
                                .filter(|r| !r.is_empty())
                                .ok_or_else(|| format!("{at_entry}: auth.method approle needs auth.role_id"))?,
                            secret_id: a.secret_id.clone(),
                            secret_id_env: a.secret_id_env.clone(),
                        },
                        other => {
                            return Err(format!(
                                "{at_entry}: unknown vault auth.method {other:?}. Known methods: token, approle"
                            ))
                        }
                    },
                };
                CredentialSource::Vault(VaultSource {
                    address,
                    mount: need("a mount", &entry.mount)?,
                    path: need("a path", &entry.path)?,
                    field: entry.field.clone().filter(|f| !f.is_empty()).unwrap_or_else(|| "credentials".to_string()),
                    auth,
                    ca_file: match &entry.ca_file {
                        Some(raw) => Some(expand_home(raw, env).ok_or_else(|| {
                            format!("{at_entry}: ca_file {raw:?} starts with ~ but HOME is not set")
                        })?),
                        None => None,
                    },
                })
            }
            "ccsd" => CredentialSource::Ccsd(CcsdSource {
                socket: PathBuf::from(need("a socket", &entry.socket)?),
                secret: need("a secret", &entry.secret)?,
            }),
            other => {
                return Err(format!(
                    "{at_entry}: unknown credential source kind {other:?}. Known kinds: file, vault, ccsd."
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

/// A vendor's login, resolved: where it comes from, and what the agent inside
/// the sandbox must be told so it reads the same file.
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

/// Where a harness's CLI keeps its login when nothing in the config names
/// one: the variable that moves its config directory, the file inside it, and
/// the directory it defaults to under the host HOME. `None` for a harness with
/// no login profile.
fn cli_layout(harness: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match harness {
        "claude" => Some((CLAUDE_CONFIG_DIR, CLAUDE_CREDENTIALS_FILE, ".claude")),
        "codex" => Some((CODEX_HOME, CODEX_AUTH_FILE, ".codex")),
        _ => None,
    }
}

/// Resolve the login for a vendor running `harness`, reading the
/// `credentials:` entry `login` names. With no `login`, the entry is the
/// harness's own name, so `credentials.claude` serves every `claude` vendor
/// that names no login. `None` for a harness with no login profile.
///
/// A `login` that names no entry is refused before any container exists. A
/// vendor with no `login` and no entry falls back to the CLI's own
/// environment, then its default directory under the host HOME.
pub fn resolve(
    harness: &str,
    login: Option<&str>,
    config: &CredentialConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<ResolvedCredential>, String> {
    let Some((config_var, file_name, default_dir)) = cli_layout(harness) else {
        return Ok(None);
    };
    let config_file = config
        .path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/workctl/config.yaml".to_string());
    let mount_dir = format!("{}/{}", forge_sandbox::LOGIN_HOME, default_dir);
    let container_env = vec![(config_var.to_string(), mount_dir)];
    let entry = login.unwrap_or(harness);
    if let Some(source) = config.vendors.get(entry) {
        return Ok(Some(ResolvedCredential {
            source: source.clone(),
            chosen_by: format!("credentials.{entry} in {config_file}"),
            container_env,
        }));
    }
    if let Some(name) = login {
        return Err(format!(
            "login profile {name} is named by a vendor but has no credentials.{name} entry in \
             {config_file}. Add credentials.{name} with a kind and path, or remove login: {name} \
             from the vendor."
        ));
    }
    if let Some(dir) = env(config_var).filter(|d| !d.is_empty()) {
        return Ok(Some(ResolvedCredential {
            source: CredentialSource::File {
                path: Path::new(&dir).join(file_name),
            },
            chosen_by: format!("${config_var} (no credentials.{harness} entry in {config_file})"),
            container_env,
        }));
    }
    let home = env("HOME").ok_or_else(|| {
        format!(
            "{harness} login cannot be located: no credentials.{harness} entry in {config_file}, \
             ${config_var} is unset and HOME is not set"
        )
    })?;
    Ok(Some(ResolvedCredential {
        source: CredentialSource::File {
            path: Path::new(&home).join(default_dir).join(file_name),
        },
        chosen_by: format!(
            "the {harness} CLI default ~/{default_dir} (no credentials.{harness} entry in \
             {config_file}, ${config_var} unset)"
        ),
        container_env,
    }))
}

/// The variable and host directory an unsandboxed run must export when its
/// vendor names a login: the CLI then reads that login's directory, not the
/// operator's own `$CLAUDE_CONFIG_DIR`. `None` when the vendor names no login.
///
/// The CLI only finds a file called by its own name in its config directory,
/// so a login whose path is named otherwise is refused here rather than
/// exporting a directory that does not hold it. A credential-manager login
/// has no host file to point at, so it is refused too.
pub fn unsandboxed_login_env(
    harness: &str,
    login: &str,
    config: &CredentialConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<(String, String)>, String> {
    let Some((config_var, file_name, _)) = cli_layout(harness) else {
        return Ok(None);
    };
    let resolved = resolve(harness, Some(login), config, env)?
        .ok_or_else(|| format!("{harness} has no login profile to export"))?;
    match resolved.source {
        CredentialSource::File { path } => {
            if path.file_name().and_then(|n| n.to_str()) != Some(file_name) {
                return Err(format!(
                    "login {login} names {}, but an unsandboxed {harness} run reads {file_name} from its config directory. Name the file {file_name}, or run sandboxed.",
                    path.display()
                ));
            }
            let dir = path.parent().ok_or_else(|| format!("login {login} has no directory: {}", path.display()))?;
            Ok(Some((config_var.to_string(), dir.display().to_string())))
        }
        _ => Err(format!(
            "login {login} is held by a credential manager, which only a sandboxed run can receive. Run sandboxed, or use kind: file."
        )),
    }
}

/// A login fetched from a credential manager for one run. The file lives in
/// the run's login directory with owner-only permissions and is removed —
/// directory included — when this drops, which the run paths tie to the end
/// of the run. Nothing else ever holds the bytes on the host.
#[derive(Debug)]
pub struct FetchedLogin {
    path: PathBuf,
    dir: PathBuf,
}

impl FetchedLogin {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FetchedLogin {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A login ready for one run: the profile with its host file resolved, plus
/// the lease on a fetched file when the source is a manager.
#[derive(Debug)]
pub struct PreparedLogin {
    pub profile: forge_sandbox::AuthProfile,
    pub fetched: Option<FetchedLogin>,
}

/// Fetch a managed source's bytes. Every error names the source.
fn fetch_managed(
    source: &CredentialSource,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<u8>, String> {
    match source {
        CredentialSource::File { .. } => unreachable!("file sources are not fetched"),
        CredentialSource::Vault(v) => crate::vault::fetch(v, env),
        CredentialSource::Ccsd(c) => fetch_ccsd(c),
    }
}

/// CCSD today (its `core`, `protocol` and `peercred` crates at the time of
/// this build) mints, inspects and signs with P-256 keys and defines no
/// message that releases a stored secret; its wire format is a proposed
/// framed CBOR protocol with message types still to be numbered. Speaking a
/// release message the daemon does not define would be inventing CCSD's
/// protocol on its behalf, so this kind is configuration-complete and fails
/// closed, naming the source, until CCSD ships the message — see the decision
/// record. The socket is still probed so "unreachable" and "not supported"
/// read differently.
fn fetch_ccsd(source: &CcsdSource) -> Result<Vec<u8>, String> {
    let name = source.describe();
    if !source.socket.exists() {
        return Err(format!(
            "{name}: the ccsd daemon is unreachable: {} does not exist",
            source.socket.display()
        ));
    }
    #[cfg(unix)]
    {
        if let Err(e) = forge_uds::connect(&source.socket) {
            return Err(format!("{name}: the ccsd daemon is unreachable: {e}"));
        }
    }
    Err(format!(
        "{name}: the ccsd daemon defines no secret-release message yet (it mints and signs P-256 keys \
         only), so workctl cannot fetch this login from it. Use kind: vault or kind: file until CCSD \
         ships secret release; see docs/technical/credential-sources.md."
    ))
}

/// Resolve `vendor_id`'s login and, for a manager source, fetch it into
/// `run_dir`. `run_dir` is the run's own confined login directory; `None`
/// means there is no confined run to receive a fetched login, so a manager
/// source is refused rather than written under the host HOME.
pub fn prepare_login(
    harness: &str,
    login: Option<&str>,
    config: &CredentialConfig,
    env: &dyn Fn(&str) -> Option<String>,
    run_dir: Option<&Path>,
) -> Result<Option<PreparedLogin>, String> {
    let Some(mut profile) = crate::presets::auth_profile(harness) else {
        return Ok(None);
    };
    let entry = login.unwrap_or(harness);
    let Some(resolved) = resolve(harness, login, config, env)? else {
        return Ok(Some(PreparedLogin {
            profile,
            fetched: None,
        }));
    };
    let chosen = format!(
        "source kind {} ({}) chosen by {}",
        resolved.source.kind(),
        resolved.source.describe(),
        resolved.chosen_by
    );
    let (host_file, fetched) = match resolved.source.host_file() {
        Some(path) => (path.to_path_buf(), None),
        None => {
            let Some(run_dir) = run_dir else {
                return Err(format!(
                    "{entry} login comes from a credential manager ({chosen}), which needs a confined \
                     run: the fetched login is written only into the run's sandbox mount, never under the \
                     host HOME. Configure the agent sandbox or use kind: file."
                ));
            };
            let bytes = fetch_managed(&resolved.source, env)?;
            let file_name = Path::new(&profile.credential_paths[0])
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_else(|| CLAUDE_CREDENTIALS_FILE.into());
            let fetched =
                write_fetched(run_dir, &file_name, &bytes).map_err(|e| format!("{chosen}: {e}"))?;
            (fetched.path.clone(), Some(fetched))
        }
    };
    // Messages name the login entry, so two claude logins read apart.
    profile.vendor = entry.to_string();
    profile.host_credential_files = vec![host_file];
    profile.container_env = resolved.container_env;
    profile.source_note = chosen;
    Ok(Some(PreparedLogin { profile, fetched }))
}

/// Write the fetched bytes as the only file in a fresh, owner-only run dir.
fn write_fetched(
    run_dir: &Path,
    file_name: &std::ffi::OsStr,
    bytes: &[u8],
) -> Result<FetchedLogin, String> {
    if run_dir.exists() {
        // A previous run that died without dropping its lease.
        std::fs::remove_dir_all(run_dir).map_err(|e| {
            format!(
                "cannot clear the stale login directory {}: {e}",
                run_dir.display()
            )
        })?;
    }
    std::fs::create_dir_all(run_dir)
        .map_err(|e| format!("cannot create {}: {e}", run_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot restrict {}: {e}", run_dir.display()))?;
    }
    let path = run_dir.join(file_name);
    let lease = FetchedLogin {
        path: path.clone(),
        dir: run_dir.to_path_buf(),
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    std::io::Write::write_all(&mut file, bytes)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(lease)
}

/// The login profile for a vendor running `harness` (and naming `login`, if
/// any) with a `file` source resolved from the default config file and `env`.
/// A manager source is refused here, since there is no run to receive it —
/// use [`prepare_login`] with the run's login directory for that. `None` for
/// a harness with no profile.
pub fn auth_profile_for(
    harness: &str,
    login: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<forge_sandbox::AuthProfile>, String> {
    let config = load_default(env)?;
    auth_profile_with(harness, login, &config, env)
}

/// [`auth_profile_for`] against an already-loaded config.
pub fn auth_profile_with(
    harness: &str,
    login: Option<&str>,
    config: &CredentialConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<forge_sandbox::AuthProfile>, String> {
    Ok(prepare_login(harness, login, config, env, None)?.map(|p| p.profile))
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

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("forge-agent-cred-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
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
        let r = resolve("claude", None, &cfg, &env).unwrap().unwrap();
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
        let r = resolve("claude", None, &cfg, &env).unwrap().unwrap();
        assert_eq!(
            r.source.host_file(),
            Some(Path::new("/home/u/.claude-work/.credentials.json"))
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
        let r = resolve("claude", None, &CredentialConfig::default(), &env)
            .unwrap()
            .unwrap();
        assert_eq!(
            r.source.host_file(),
            Some(Path::new("/home/u/.claude/.credentials.json"))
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
            "credentials:\n  claude:\n    kind: keychain\n    path: secret/claude\n",
            Some(Path::new("/cfg/workctl/config.yaml")),
            &env,
        )
        .unwrap_err();
        assert!(
            err.contains("unknown credential source kind \"keychain\""),
            "{err}"
        );
        assert!(
            err.contains("credentials.claude") && err.contains("/cfg/workctl/config.yaml"),
            "{err}"
        );
        let err =
            parse_config("credentials:\n  claude:\n    kind: file\n", None, &env).unwrap_err();
        assert!(err.contains("needs a path"), "{err}");
    }

    #[test]
    fn vault_and_ccsd_entries_parse_with_their_own_fields() {
        let env = env_of(&[("HOME", "/home/u")]);
        let cfg = parse_config(
            "credentials:\n  claude:\n    kind: vault\n    address: https://vault.example:8200\n    mount: secret\n    path: agents/claude\n    field: login\n    ca_file: ~/ca.pem\n    auth:\n      method: approle\n      role_id: r1\n      secret_id_env: VAULT_SECRET\n",
            None,
            &env,
        )
        .unwrap();
        match &cfg.vendors["claude"] {
            CredentialSource::Vault(v) => {
                assert_eq!(v.address, "https://vault.example:8200");
                assert_eq!(
                    (v.mount.as_str(), v.path.as_str(), v.field.as_str()),
                    ("secret", "agents/claude", "login")
                );
                assert_eq!(v.ca_file, Some(PathBuf::from("/home/u/ca.pem")));
                assert_eq!(
                    v.auth,
                    VaultAuth::AppRole {
                        mount: "approle".into(),
                        role_id: "r1".into(),
                        secret_id: None,
                        secret_id_env: Some("VAULT_SECRET".into())
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        let cfg = parse_config(
            "credentials:\n  claude:\n    kind: vault\n    address: http://127.0.0.1:8200\n    mount: kv\n    path: c\n",
            None,
            &env,
        )
        .unwrap();
        match &cfg.vendors["claude"] {
            CredentialSource::Vault(v) => {
                assert_eq!(v.field, "credentials");
                assert_eq!(
                    v.auth,
                    VaultAuth::Token {
                        token: None,
                        token_env: None
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        let cfg = parse_config(
            "credentials:\n  claude:\n    kind: ccsd\n    socket: /run/ccsd/core.sock\n    secret: agents/claude-login\n",
            None,
            &env,
        )
        .unwrap();
        assert_eq!(
            cfg.vendors["claude"],
            CredentialSource::Ccsd(CcsdSource {
                socket: "/run/ccsd/core.sock".into(),
                secret: "agents/claude-login".into()
            })
        );
        for (yaml, needle) in [
            ("credentials:\n  claude:\n    kind: vault\n    mount: s\n    path: p\n", "needs an address"),
            ("credentials:\n  claude:\n    kind: vault\n    address: vault.example:8200\n    mount: s\n    path: p\n", "must start with http://"),
            ("credentials:\n  claude:\n    kind: vault\n    address: http://x\n    mount: s\n    path: p\n    auth:\n      method: ldap\n", "unknown vault auth.method \"ldap\""),
            ("credentials:\n  claude:\n    kind: vault\n    address: http://x\n    mount: s\n    path: p\n    auth:\n      method: approle\n", "needs auth.role_id"),
            ("credentials:\n  claude:\n    kind: ccsd\n    socket: /s\n", "needs a secret"),
        ] {
            let err = parse_config(yaml, None, &env).unwrap_err();
            assert!(err.contains(needle), "{yaml}\n{err}");
        }
    }

    #[test]
    fn a_harness_without_a_profile_resolves_to_nothing() {
        let env = env_of(&[("HOME", "/home/u")]);
        assert_eq!(
            resolve("opencode", None, &CredentialConfig::default(), &env).unwrap(),
            None
        );
        assert!(
            auth_profile_with("opencode", None, &CredentialConfig::default(), &env)
                .unwrap()
                .is_none()
        );
    }

    /// An unsandboxed run with a named login exports the directory that login
    /// lives in, not the operator's own `$CLAUDE_CONFIG_DIR`. A login whose
    /// file the CLI would not find under that directory is refused by name.
    #[test]
    fn an_unsandboxed_named_login_exports_its_own_directory() {
        let env = env_of(&[
            ("HOME", "/home/u"),
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude-sd"),
        ]);
        let cfg = two_claude_logins();
        assert_eq!(
            unsandboxed_login_env("claude", "claude-lg", &cfg, &env).unwrap(),
            Some((
                "CLAUDE_CONFIG_DIR".to_string(),
                "/home/u/.claude-lg".to_string()
            ))
        );
        let codex = parse_config(
            "credentials:\n  codex-work:\n    kind: file\n    path: /home/u/.codex-work/auth.json\n",
            None,
            &env,
        )
        .unwrap();
        assert_eq!(
            unsandboxed_login_env("codex", "codex-work", &codex, &env).unwrap(),
            Some(("CODEX_HOME".to_string(), "/home/u/.codex-work".to_string()))
        );
        assert_eq!(
            unsandboxed_login_env("opencode", "x", &cfg, &env).unwrap(),
            None
        );
        let odd = parse_config(
            "credentials:\n  claude-odd:\n    kind: file\n    path: /home/u/odd/login.json\n",
            None,
            &env,
        )
        .unwrap();
        let err = unsandboxed_login_env("claude", "claude-odd", &odd, &env).unwrap_err();
        assert!(err.contains("reads .credentials.json"), "{err}");
    }

    fn two_claude_logins() -> CredentialConfig {
        parse_config(
            "credentials:\n  claude-sd:\n    kind: file\n    path: ~/.claude-sd/.credentials.json\n  \
             claude-lg:\n    kind: file\n    path: ~/.claude-lg/.credentials.json\n",
            Some(Path::new("/home/u/.config/workctl/config.yaml")),
            &env_of(&[("HOME", "/home/u")]),
        )
        .unwrap()
    }

    /// A vendor names its login; two logins of one harness resolve to two
    /// host files, and the container sees the same config dir for both.
    #[test]
    fn a_named_login_picks_its_own_file_for_the_same_harness() {
        let env = env_of(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/cfgdir")]);
        let cfg = two_claude_logins();
        let sd = auth_profile_with("claude", Some("claude-sd"), &cfg, &env)
            .unwrap()
            .unwrap();
        let lg = auth_profile_with("claude", Some("claude-lg"), &cfg, &env)
            .unwrap()
            .unwrap();
        assert_eq!(sd.vendor, "claude-sd");
        assert_eq!(
            sd.host_credential_files,
            vec![PathBuf::from("/home/u/.claude-sd/.credentials.json")]
        );
        assert_eq!(
            lg.host_credential_files,
            vec![PathBuf::from("/home/u/.claude-lg/.credentials.json")]
        );
        assert_eq!(sd.container_env, lg.container_env);
        assert_eq!(
            sd.container_env,
            vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                format!("{}/.claude", forge_sandbox::LOGIN_HOME)
            )]
        );
    }

    /// Without a `login:` the harness's own entry is used, and a claude-named
    /// entry never answers for plain `claude`.
    #[test]
    fn a_vendor_without_a_login_does_not_borrow_a_named_entry() {
        let env = env_of(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/cfgdir")]);
        let r = resolve("claude", None, &two_claude_logins(), &env)
            .unwrap()
            .unwrap();
        assert_eq!(
            r.source,
            CredentialSource::File {
                path: "/cfgdir/.credentials.json".into()
            }
        );
    }

    /// A login that names no entry is refused by name, before any run.
    #[test]
    fn a_login_naming_a_missing_entry_is_refused_by_name() {
        let env = env_of(&[("HOME", "/home/u")]);
        let err = resolve("claude", Some("claude-work"), &two_claude_logins(), &env).unwrap_err();
        assert!(err.contains("login profile claude-work"), "{err}");
        assert!(err.contains("credentials.claude-work"), "{err}");
    }

    /// Codex through the same sandbox path as claude: `auth.json` is mounted
    /// read-only under the login HOME, `CODEX_HOME` points the CLI at it, and
    /// an API key set alongside the login is refused.
    #[test]
    fn codex_login_mounts_auth_json_and_refuses_an_api_key() {
        let dir = scratch("codex-mount");
        let auth = dir.join("auth.json");
        std::fs::write(&auth, "{}").unwrap();
        let home = dir.display().to_string();
        let env = env_of(&[("HOME", "/home/u"), ("CODEX_HOME", home.as_str())]);
        let profile = auth_profile_with("codex", None, &CredentialConfig::default(), &env)
            .unwrap()
            .unwrap();
        let config = forge_core::SandboxConfig {
            image: "alpine:3".into(),
            ..Default::default()
        };
        let scoped =
            forge_sandbox::apply_login_profile(&config, &profile, Path::new("/home/u"), &env, 0)
                .unwrap();
        let argv = forge_sandbox::docker_argv(&scoped, &dir, &[])
            .unwrap()
            .join(" ");
        assert!(
            argv.contains(&format!(
                "-v {}:{}/.codex/auth.json:ro",
                auth.display(),
                forge_sandbox::LOGIN_HOME
            )),
            "{argv}"
        );
        assert!(
            argv.contains(&format!(
                "-e CODEX_HOME={}/.codex",
                forge_sandbox::LOGIN_HOME
            )),
            "{argv}"
        );

        let keyed = env_of(&[
            ("HOME", "/home/u"),
            ("CODEX_HOME", home.as_str()),
            ("OPENAI_API_KEY", "sk-test"),
        ]);
        let err =
            forge_sandbox::apply_login_profile(&config, &profile, Path::new("/home/u"), &keyed, 0)
                .unwrap_err();
        assert!(err.contains("OPENAI_API_KEY"), "{err}");
    }

    /// Codex: `CODEX_HOME` picks the directory, the mount is `auth.json`
    /// under the login HOME, and the CLI is pointed there.
    #[test]
    fn codex_resolves_auth_json_under_codex_home() {
        let env = env_of(&[("HOME", "/home/u"), ("CODEX_HOME", "/cx")]);
        let p = auth_profile_with("codex", None, &CredentialConfig::default(), &env)
            .unwrap()
            .unwrap();
        assert_eq!(p.credential_paths, vec![".codex/auth.json".to_string()]);
        assert_eq!(
            p.host_credential_files,
            vec![PathBuf::from("/cx/auth.json")]
        );
        assert_eq!(
            p.container_env,
            vec![(
                "CODEX_HOME".to_string(),
                format!("{}/.codex", forge_sandbox::LOGIN_HOME)
            )]
        );
        assert!(p.api_key_env.contains(&"OPENAI_API_KEY".to_string()));
    }

    #[test]
    fn the_resolved_profile_carries_the_host_file_env_and_source_note() {
        let env = env_of(&[("HOME", "/home/u"), ("CLAUDE_CONFIG_DIR", "/cfgdir")]);
        let p = auth_profile_with("claude", None, &CredentialConfig::default(), &env)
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
            p.source_note.contains("source kind file")
                && p.source_note.contains("chosen by $CLAUDE_CONFIG_DIR"),
            "{}",
            p.source_note
        );
    }

    #[test]
    fn load_default_reads_the_file_and_treats_a_missing_one_as_empty() {
        let root = scratch("credcfg");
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
        assert_eq!(
            loaded.vendors["claude"].host_file(),
            Some(Path::new("/logins/c.json"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn vault_config(address: &str) -> CredentialConfig {
        let mut vendors = BTreeMap::new();
        vendors.insert(
            "claude".to_string(),
            CredentialSource::Vault(VaultSource {
                address: address.to_string(),
                mount: "secret".into(),
                path: "agents/claude".into(),
                field: "credentials".into(),
                auth: VaultAuth::Token {
                    token: Some("s.good".into()),
                    token_env: None,
                },
                ca_file: None,
            }),
        );
        CredentialConfig {
            path: Some("/cfg/workctl/config.yaml".into()),
            vendors,
        }
    }

    fn vault_double() -> crate::vault::test_double::Server {
        crate::vault::test_double::start(crate::vault::test_double::Behaviour {
            token: "s.good".into(),
            approle: None,
            secrets: vec![(
                "secret/agents/claude".into(),
                serde_json::json!({"credentials": "{\"claudeAiOauth\":{\"expiresAt\":99999999999999}}"}),
            )],
            chunked: false,
        })
    }

    /// Criterion 4: the fetched login is written only into the run's own
    /// directory, owner-only, never under HOME, and is gone once the lease
    /// drops.
    #[test]
    fn a_managed_login_lives_only_in_the_run_directory_for_the_lease() {
        let server = vault_double();
        let home = scratch("vault-home");
        let run_dir = scratch("vault-run").join("login");
        let home_s = home.display().to_string();
        let env = env_of(&[("HOME", home_s.as_str())]);
        let prepared = prepare_login(
            "claude",
            None,
            &vault_config(&server.address),
            &env,
            Some(&run_dir),
        )
        .unwrap()
        .unwrap();
        let lease = prepared.fetched.expect("a manager source yields a lease");
        let path = lease.path().to_path_buf();
        assert_eq!(path, run_dir.join(".credentials.json"));
        assert_eq!(prepared.profile.host_credential_files, vec![path.clone()]);
        assert!(
            prepared.profile.source_note.contains("source kind vault"),
            "{}",
            prepared.profile.source_note
        );
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("claudeAiOauth"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert!(
            !home.join(".claude").exists(),
            "nothing may be written under HOME"
        );
        // The host-side check reads the fetched file, not HOME.
        forge_sandbox::check_login(&prepared.profile, &home, 1_800_000_000).unwrap();
        drop(lease);
        assert!(
            !path.exists() && !run_dir.exists(),
            "the lease must remove the file and its directory"
        );
        assert!(!home.join(".claude").exists());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(run_dir.parent().unwrap());
    }

    /// Criterion 5: unreachable or refusing manager → no run, source named.
    #[test]
    fn an_unreachable_or_refusing_manager_stops_before_any_file_is_written() {
        let run_dir = scratch("vault-refused").join("login");
        let env = env_of(&[("HOME", "/home/u")]);
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let err =
            prepare_login("claude", None, &vault_config(&addr), &env, Some(&run_dir)).unwrap_err();
        assert!(
            err.contains(&format!("vault {addr} secret/agents/claude#credentials")),
            "{err}"
        );
        assert!(err.contains("cannot connect"), "{err}");
        assert!(!run_dir.exists());

        let server = vault_double();
        let mut cfg = vault_config(&server.address);
        if let Some(CredentialSource::Vault(v)) = cfg.vendors.get_mut("claude") {
            v.auth = VaultAuth::Token {
                token: Some("s.wrong".into()),
                token_env: None,
            };
        }
        let err = prepare_login("claude", None, &cfg, &env, Some(&run_dir)).unwrap_err();
        assert!(err.contains("refused the read (HTTP 403)"), "{err}");
        assert!(!run_dir.exists());
        let _ = std::fs::remove_dir_all(run_dir.parent().unwrap());
    }

    #[test]
    fn a_managed_source_without_a_confined_run_is_refused() {
        let server = vault_double();
        let env = env_of(&[("HOME", "/home/u")]);
        let err =
            auth_profile_with("claude", None, &vault_config(&server.address), &env).unwrap_err();
        assert!(err.contains("needs a confined run"), "{err}");
        assert!(err.contains("never under the host HOME"), "{err}");
        assert!(err.contains("source kind vault"), "{err}");
    }

    #[test]
    fn the_ccsd_kind_fails_closed_naming_the_socket_and_reason() {
        let dir = scratch("ccsd");
        let env = env_of(&[("HOME", "/home/u")]);
        let mut vendors = BTreeMap::new();
        vendors.insert(
            "claude".to_string(),
            CredentialSource::Ccsd(CcsdSource {
                socket: dir.join("core.sock"),
                secret: "claude-login".into(),
            }),
        );
        let cfg = CredentialConfig {
            path: None,
            vendors,
        };
        let err = prepare_login("claude", None, &cfg, &env, Some(&dir.join("login"))).unwrap_err();
        assert!(
            err.contains("ccsd") && err.contains("core.sock") && err.contains("unreachable"),
            "{err}"
        );
        #[cfg(unix)]
        {
            let _listener = std::os::unix::net::UnixListener::bind(dir.join("core.sock")).unwrap();
            let err =
                prepare_login("claude", None, &cfg, &env, Some(&dir.join("login"))).unwrap_err();
            assert!(
                err.contains("defines no secret-release message yet"),
                "{err}"
            );
            assert!(err.contains("secret claude-login"), "{err}");
        }
        assert!(!dir.join("login").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
