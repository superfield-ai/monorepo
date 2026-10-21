//! The state file: the session credential, the CCSD key IDs, and the latest offer, nothing else.
//!
//! It holds the origin, the agent ID, the session token and its expiry, and the ID of the CCSD key that
//! claimed, and of the development-device key. A key ID only names a key inside CCSD; it is not key material. The file is written with
//! mode 0600 under a 0700 directory, through a temporary file and a rename, so a reader never sees half
//! a file. A file or directory that others can read is refused, not repaired.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::Fail;

pub const FILE_MODE: u32 = 0o600;
pub const DIR_MODE: u32 = 0o700;

/// What the CLI remembers between runs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct State {
    /// The CCSD key ID, base64url.
    pub key_id: Option<String>,
    pub origin: Option<String>,
    pub agent_id: Option<String>,
    pub token: Option<String>,
    pub expires_at: Option<u64>,
    /// The CCSD ID of the development-device key. It is never the agent key, and it outlives a re-pairing.
    pub device_key_id: Option<String>,
    /// The latest passing decision, kept so `sf accept-advance` names exactly what `sf eligibility` showed.
    pub decision_id: Option<String>,
    pub terms_version: Option<String>,
    pub offer_minor: Option<u64>,
}

/// The state file path: `--state`, then `SF_STATE`, then `$XDG_STATE_HOME/superfield/session.json`,
/// then `~/.local/state/superfield/session.json`.
pub fn path(flag: Option<PathBuf>) -> Result<PathBuf, Fail> {
    if let Some(p) = flag {
        return Ok(p);
    }
    if let Some(p) = std::env::var_os("SF_STATE").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let base =
        match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => match std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                Some(h) => PathBuf::from(h).join(".local/state"),
                None => return Err(Fail::usage(
                    "no home directory to keep the session in. Pass --state PATH or set SF_STATE.",
                )),
            },
        };
    Ok(base.join("superfield").join("session.json"))
}

fn loose(mode: u32) -> bool {
    mode & 0o077 != 0
}

/// Read the state, or `None` when there is no file yet.
pub fn load(path: &Path) -> Result<Option<State>, Fail> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Fail::new(format!("cannot read {}: {e}.", path.display()))),
    };
    if loose(meta.permissions().mode()) {
        return Err(Fail::new(format!(
            "{} is readable by other users, so its session is not trusted. Delete it and run sf pair again.",
            path.display()
        )));
    }
    let text = fs::read_to_string(path)
        .map_err(|e| Fail::new(format!("cannot read {}: {e}.", path.display())))?;
    let doc: serde_json::Value = serde_json::from_str(&text).map_err(|_| {
        Fail::new(format!(
            "{} is not a session file. Move it aside and run sf pair again.",
            path.display()
        ))
    })?;
    let text_of = |k: &str| doc.get(k).and_then(|v| v.as_str()).map(str::to_string);
    Ok(Some(State {
        key_id: text_of("key_id"),
        origin: text_of("origin"),
        agent_id: text_of("agent_id"),
        token: text_of("token"),
        expires_at: doc.get("expires_at").and_then(|v| v.as_u64()),
        device_key_id: text_of("device_key_id"),
        decision_id: text_of("decision_id"),
        terms_version: text_of("terms_version"),
        offer_minor: doc.get("offer_minor").and_then(|v| v.as_u64()),
    }))
}

/// Write the state with mode 0600, creating its directory with mode 0700.
pub fn save(path: &Path, state: &State) -> Result<(), Fail> {
    let fail = |what: &str, e: std::io::Error| {
        Fail::new(format!(
            "cannot {what} {}: {e}. Pass --state with a path you can write.",
            path.display()
        ))
    };
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(&dir)
            .map_err(|e| fail("create the directory of", e))?;
    }
    let dir_mode = fs::metadata(&dir)
        .map_err(|e| fail("inspect the directory of", e))?
        .permissions()
        .mode();
    if loose(dir_mode) {
        return Err(Fail::new(format!(
            "{} is open to other users (mode {:o}). Run chmod 700 on it, or pass --state with a private path.",
            dir.display(),
            dir_mode & 0o777
        )));
    }
    let mut doc = serde_json::Map::new();
    let mut put = |k: &str, v: Option<serde_json::Value>| {
        if let Some(v) = v {
            doc.insert(k.into(), v);
        }
    };
    put("origin", state.origin.clone().map(Into::into));
    put("agent_id", state.agent_id.clone().map(Into::into));
    put("key_id", state.key_id.clone().map(Into::into));
    put("token", state.token.clone().map(Into::into));
    put("expires_at", state.expires_at.map(Into::into));
    put("device_key_id", state.device_key_id.clone().map(Into::into));
    put("decision_id", state.decision_id.clone().map(Into::into));
    put("terms_version", state.terms_version.clone().map(Into::into));
    put("offer_minor", state.offer_minor.map(Into::into));
    let body = serde_json::Value::Object(doc).to_string();

    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(&tmp)
        .map_err(|e| fail("write", e))?;
    // The umask can only narrow the mode. Set it anyway, so the file is 0600 exactly.
    f.set_permissions(fs::Permissions::from_mode(FILE_MODE))
        .and_then(|()| f.write_all(body.as_bytes()))
        .and_then(|()| f.sync_all())
        .map_err(|e| fail("write", e))?;
    fs::rename(&tmp, path).map_err(|e| fail("write", e))
}
