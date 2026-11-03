//! The two provider volumes of a native agent turn (`ctl-native-agent-volumes`, `docs/architecture.md`, "The
//! native agent sandbox", "Not observed, and not implemented"). Rules this file keeps:
//!
//! - **The worktree volume is an isolated copy.** The approved worktree is walked, never mounted. Its files are
//!   copied into a fresh provider volume bounded by a byte quota and an entry count. The top-level `.git` entry is
//!   left out: a linked worktree's `.git` file points into the main checkout and every other worktree.
//! - **Refused by name, before any volume exists.** A worktree outside the worktrees root is `cross-worktree-path`.
//!   A symlink that resolves outside the worktree is `symlink-escapes-worktree`. A credential or key path, in the
//!   worktree's own path or inside it, is `secret-path`. A copy over the bound is `worktree-too-large`.
//! - **The login home volume is created empty.** No host credential file is mounted or copied by this module. The
//!   vendor login reaches the volume only through the declared credential delivery, a separate step.
//! - **Removed on every exit path.** [`TurnVolumes`] removes both volumes in [`TurnVolumes::finish`] for a normal,
//!   failed or cancelled end, and in `Drop` for a panic or an early return. A process that died leaves volumes
//!   under [`VOLUME_PREFIX`], and [`reap_leftover_turn_volumes`] removes them at restart. A removal that fails is
//!   an error, never a clean end.
//!
//! `native_agent_turn.rs` (`ctl-native-agent-turn-run`) mounts these volumes into the turn's job, reads the
//! worktree copy back and removes both. The provider is a trait. `native_agent_volume_wire.rs`
//! (`ctl-native-agent-volume-wire`) implements it over the version 1 wire. The tests here use a double.
use crate::LOGIN_HOME;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Every volume this module creates starts with this, so a restart can find the ones a dead turn left.
pub const VOLUME_PREFIX: &str = "ctl-agent-";
/// Byte bound of the worktree copy.
pub const WORKTREE_VOLUME_BYTES: u64 = 4 << 30;
/// Entry bound of the worktree copy.
pub const WORKTREE_MAX_ENTRIES: usize = 200_000;
/// Byte bound of the login home volume.
pub const LOGIN_VOLUME_BYTES: u64 = 64 << 20;

/// A refusal or provider failure. `name` is stable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeRefusal {
    pub name: &'static str,
    pub detail: String,
}

impl std::fmt::Display for VolumeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "native agent volumes refused ({}): {}",
            self.name, self.detail
        )
    }
}

fn refuse(name: &'static str, detail: impl Into<String>) -> VolumeRefusal {
    VolumeRefusal {
        name,
        detail: detail.into(),
    }
}

/// What the provider offers for volumes. Removing an absent volume is `Ok`.
pub trait VolumeProvider {
    fn create_volume(&self, name: &str, quota_bytes: u64) -> Result<(), VolumeRefusal>;
    /// Make the login home: empty, in the role that alone admits the vendor login file. A provider with no
    /// roles makes an ordinary volume, which then refuses the login file by name when it is delivered.
    fn create_login_volume(&self, name: &str, quota_bytes: u64) -> Result<(), VolumeRefusal> {
        self.create_volume(name, quota_bytes)
    }
    fn import_tree(&self, name: &str, tree: &TreeManifest) -> Result<(), VolumeRefusal>;
    fn remove_volume(&self, name: &str) -> Result<(), VolumeRefusal>;
    fn list_volumes(&self, prefix: &str) -> Result<Vec<String>, VolumeRefusal>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File {
        size: u64,
    },
    /// A symlink whose target resolves inside the worktree, relative to the worktree root.
    Symlink {
        target: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub rel: PathBuf,
    pub kind: EntryKind,
}

/// The validated, bounded listing of the worktree copy. `root` is the canonical worktree directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeManifest {
    pub root: PathBuf,
    pub entries: Vec<TreeEntry>,
    pub total_bytes: u64,
}

/// Why the turn ended, for [`TurnVolumes::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Failed,
    Cancelled,
}

pub struct TurnVolumeRequest<'a> {
    /// Names the volumes. Letters, digits, `-` and `_` only.
    pub turn_id: &'a str,
    /// The directory every approved worktree lives under.
    pub worktrees_root: &'a Path,
    /// The worktree this turn edits.
    pub worktree: &'a Path,
    pub max_bytes: u64,
}

fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        ".env"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".netrc"
            | ".git-credentials"
            | ".npmrc"
            | ".pypirc"
            | ".docker"
            | ".kube"
            | "credentials"
            | "credentials.json"
            | ".credentials.json"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
    ) || n.starts_with(".env.")
        || n.ends_with(".pem")
        || n.ends_with(".key")
        || n.ends_with(".p12")
        || n.ends_with(".pfx")
}

pub(crate) fn secret_component(path: &Path) -> Option<String> {
    path.components().find_map(|c| match c {
        Component::Normal(s) => {
            let s = s.to_string_lossy();
            is_secret_name(&s).then(|| s.into_owned())
        }
        _ => None,
    })
}

fn clean_abs(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

fn valid_turn_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn worktree_volume_name(turn_id: &str) -> String {
    format!("{VOLUME_PREFIX}{turn_id}-wt")
}
pub fn login_volume_name(turn_id: &str) -> String {
    format!("{VOLUME_PREFIX}{turn_id}-home")
}

/// Validate the worktree and list its copy. Refuses before the provider is touched.
pub fn plan_worktree_copy(req: &TurnVolumeRequest<'_>) -> Result<TreeManifest, VolumeRefusal> {
    if !clean_abs(req.worktree) || !clean_abs(req.worktrees_root) {
        return Err(refuse(
            "cross-worktree-path",
            format!(
                "worktree {} or root {} is not a clean absolute path",
                req.worktree.display(),
                req.worktrees_root.display()
            ),
        ));
    }
    if let Some(s) = secret_component(req.worktree) {
        return Err(refuse(
            "secret-path",
            format!(
                "the worktree path {} names a secret `{s}`",
                req.worktree.display()
            ),
        ));
    }
    let root = fs::canonicalize(req.worktrees_root).map_err(|e| {
        refuse(
            "cross-worktree-path",
            format!("worktrees root {}: {e}", req.worktrees_root.display()),
        )
    })?;
    let wt = fs::canonicalize(req.worktree).map_err(|e| {
        refuse(
            "cross-worktree-path",
            format!("worktree {}: {e}", req.worktree.display()),
        )
    })?;
    if wt == root || !wt.starts_with(&root) {
        return Err(refuse(
            "cross-worktree-path",
            format!(
                "{} is not a worktree under {}",
                wt.display(),
                root.display()
            ),
        ));
    }
    if let Some(s) = secret_component(&wt) {
        return Err(refuse(
            "secret-path",
            format!("the worktree path {} names a secret `{s}`", wt.display()),
        ));
    }
    let mut entries = Vec::new();
    let mut total = 0u64;
    walk(&wt, &wt, req.max_bytes, &mut entries, &mut total)?;
    Ok(TreeManifest {
        root: wt,
        entries,
        total_bytes: total,
    })
}

fn walk(
    root: &Path,
    dir: &Path,
    max_bytes: u64,
    entries: &mut Vec<TreeEntry>,
    total: &mut u64,
) -> Result<(), VolumeRefusal> {
    let io = |p: &Path, e: std::io::Error| {
        refuse("worktree-unreadable", format!("{}: {e}", p.display()))
    };
    let mut names: Vec<_> = fs::read_dir(dir)
        .map_err(|e| io(dir, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io(dir, e))?;
    names.sort_by_key(|e| e.file_name());
    for e in names {
        let path = e.path();
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        // The top-level `.git` entry points into the main checkout and the other worktrees.
        if rel == Path::new(".git") {
            continue;
        }
        if let Some(s) = secret_component(&rel) {
            return Err(refuse(
                "secret-path",
                format!(
                    "{} is a secret path (`{s}`); it is never copied into a volume",
                    rel.display()
                ),
            ));
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| io(&path, e))?;
        if entries.len() >= WORKTREE_MAX_ENTRIES {
            return Err(refuse(
                "worktree-too-large",
                format!("more than {WORKTREE_MAX_ENTRIES} entries"),
            ));
        }
        if meta.file_type().is_symlink() {
            let resolved = fs::canonicalize(&path).map_err(|e| {
                refuse(
                    "symlink-escapes-worktree",
                    format!("symlink {} does not resolve: {e}", rel.display()),
                )
            })?;
            let Ok(inside) = resolved.strip_prefix(root) else {
                return Err(refuse(
                    "symlink-escapes-worktree",
                    format!(
                        "symlink {} resolves to {}, outside the worktree",
                        rel.display(),
                        resolved.display()
                    ),
                ));
            };
            if let Some(s) = secret_component(inside) {
                return Err(refuse(
                    "secret-path",
                    format!("symlink {} points at a secret `{s}`", rel.display()),
                ));
            }
            entries.push(TreeEntry {
                rel,
                kind: EntryKind::Symlink {
                    target: inside.to_path_buf(),
                },
            });
        } else if meta.is_dir() {
            entries.push(TreeEntry {
                rel,
                kind: EntryKind::Dir,
            });
            walk(root, &path, max_bytes, entries, total)?;
        } else if meta.is_file() {
            *total = total.saturating_add(meta.len());
            if *total > max_bytes {
                return Err(refuse(
                    "worktree-too-large",
                    format!("the copy passes {max_bytes} bytes at {}", rel.display()),
                ));
            }
            entries.push(TreeEntry {
                rel,
                kind: EntryKind::File { size: meta.len() },
            });
        } else {
            return Err(refuse(
                "worktree-unreadable",
                format!("{} is a special file", rel.display()),
            ));
        }
    }
    Ok(())
}

/// The two volumes of one turn. Removes both on [`finish`](Self::finish) or on drop.
pub struct TurnVolumes<'p> {
    provider: &'p dyn VolumeProvider,
    pub worktree_volume: String,
    pub login_volume: String,
    pub worktree_mount: &'static str,
    pub login_mount: &'static str,
    armed: bool,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Defeat {
    None,
    /// The cancel path leaves the volumes behind.
    SkipRemoveOnCancel,
}
#[cfg(test)]
thread_local! {
    pub(crate) static DEFEAT: std::cell::Cell<Defeat> = const { std::cell::Cell::new(Defeat::None) };
}

/// Create both volumes for a turn. On any failure the volumes already created are removed.
pub fn prepare_turn_volumes<'p>(
    provider: &'p dyn VolumeProvider,
    req: &TurnVolumeRequest<'_>,
) -> Result<TurnVolumes<'p>, VolumeRefusal> {
    if !valid_turn_id(req.turn_id) {
        return Err(refuse(
            "turn-id-invalid",
            "a turn id is 1 to 64 letters, digits, `-` or `_`",
        ));
    }
    let manifest = plan_worktree_copy(req)?;
    let vols = TurnVolumes {
        provider,
        worktree_volume: worktree_volume_name(req.turn_id),
        login_volume: login_volume_name(req.turn_id),
        worktree_mount: crate::STABLE_WORKDIR,
        login_mount: LOGIN_HOME,
        armed: true,
    };
    // From here `vols` removes whatever exists if a step fails, because its drop runs.
    provider.create_volume(&vols.worktree_volume, req.max_bytes.max(1))?;
    provider.import_tree(&vols.worktree_volume, &manifest)?;
    provider.create_login_volume(&vols.login_volume, LOGIN_VOLUME_BYTES)?;
    Ok(vols)
}

impl TurnVolumes<'_> {
    fn remove_all(&mut self) -> Result<(), VolumeRefusal> {
        self.armed = false;
        let a = self.provider.remove_volume(&self.worktree_volume);
        let b = self.provider.remove_volume(&self.login_volume);
        match (a, b) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), _) | (_, Err(e)) => Err(refuse(
                "volume-removal-failed",
                format!("a turn volume is left behind: {e}"),
            )),
        }
    }

    /// End the turn and remove both volumes. The end reason does not change what is removed.
    pub fn finish(mut self, end: TurnEnd) -> Result<(), VolumeRefusal> {
        #[cfg(test)]
        if end == TurnEnd::Cancelled && DEFEAT.with(|d| d.get()) == Defeat::SkipRemoveOnCancel {
            self.armed = false;
            return Ok(());
        }
        let _ = end;
        self.remove_all()
    }
}

impl Drop for TurnVolumes<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Best effort on a panic or early return. `reap_leftover_turn_volumes` finds any that remain.
            let _ = self.remove_all();
        }
    }
}

/// At restart: remove every volume a dead turn left. Returns the names removed. A volume that cannot be removed
/// is an error naming it.
pub fn reap_leftover_turn_volumes(
    provider: &dyn VolumeProvider,
) -> Result<Vec<String>, VolumeRefusal> {
    let mut removed = Vec::new();
    for name in provider.list_volumes(VOLUME_PREFIX)? {
        if !name.starts_with(VOLUME_PREFIX) {
            continue;
        }
        provider
            .remove_volume(&name)
            .map_err(|e| refuse("volume-removal-failed", format!("leftover {name}: {e}")))?;
        removed.push(name);
    }
    Ok(removed)
}
