//! The on-disk store. One directory per key under `entries/<aa>/<key>/`
//! holding the output files exactly as rustc wrote them plus `meta.json`.
//! An entry becomes visible only by renaming a fully written temporary
//! directory into place, so a reader never sees a partial entry, and a
//! process killed mid-store leaves a stray `tmp/` directory that nothing
//! reads. Files are made read-only so an in-place write to a restored
//! (hardlinked) file fails loudly instead of corrupting the store.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const META: &str = "meta.json";

#[derive(Debug, Serialize, Deserialize)]
pub struct Meta {
    pub crate_name: String,
    pub outputs: Vec<String>,
    /// rustc's stderr with the out-dir replaced by [`OUT_MARK`].
    pub stderr: String,
    pub stdout: String,
    pub rustc_version: String,
}

/// Stands for the out-dir inside stored stderr (cargo's JSON artifact
/// notifications name absolute paths in it).
pub const OUT_MARK: &str = "\u{1}OUT\u{1}";

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Store {
            root: root.to_path_buf(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn entry_dir(&self, key: &str) -> PathBuf {
        self.root.join("entries").join(&key[..2]).join(key)
    }

    /// The entry for `key`, if it is complete: a readable `meta.json` and
    /// every output it names present.
    pub fn lookup(&self, key: &str) -> Option<(Meta, PathBuf)> {
        let dir = self.entry_dir(key);
        let text = std::fs::read_to_string(dir.join(META)).ok()?;
        let meta: Meta = serde_json::from_str(&text).ok()?;
        if meta.outputs.iter().all(|o| dir.join(o).is_file()) {
            Some((meta, dir))
        } else {
            None
        }
    }

    /// Store `files` (already written by rustc in `out_dir`) under `key`.
    /// Returns the bytes stored, or `Ok(0)` when another process stored the
    /// same key first.
    pub fn insert(&self, key: &str, out_dir: &Path, meta: &Meta) -> std::io::Result<u64> {
        let tmp_root = self.root.join("tmp");
        std::fs::create_dir_all(&tmp_root)?;
        let tmp = tmp_root.join(format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            &key[..8]
        ));
        std::fs::create_dir_all(&tmp)?;
        let mut bytes = 0;
        let result = (|| {
            for name in &meta.outputs {
                let to = tmp.join(name);
                std::fs::copy(out_dir.join(name), &to)?;
                bytes += std::fs::metadata(&to)?.len();
                set_readonly(&to)?;
            }
            std::fs::write(tmp.join(META), serde_json::to_vec(meta).unwrap_or_default())?;
            let dest = self.entry_dir(key);
            std::fs::create_dir_all(dest.parent().expect("entry has a parent"))?;
            match std::fs::rename(&tmp, &dest) {
                Ok(()) => Ok(bytes),
                Err(_) if self.lookup(key).is_some() => Ok(0), // another run won
                Err(_) => {
                    // The destination exists but is incomplete (an output was
                    // removed, or meta.json is unreadable): it can never be
                    // used, so replace it.
                    let _ = make_writable_tree(&dest);
                    std::fs::remove_dir_all(&dest)?;
                    std::fs::rename(&tmp, &dest).map(|()| bytes)
                }
            }
        })();
        if result.is_err() || result.as_ref().is_ok_and(|b| *b == 0) {
            let _ = make_writable_tree(&tmp);
            let _ = std::fs::remove_dir_all(&tmp);
        }
        result
    }
}

fn set_readonly(p: &Path) -> std::io::Result<()> {
    let mut perm = std::fs::metadata(p)?.permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(p, perm)
}

fn make_writable_tree(dir: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)?.flatten() {
        let mut perm = e.metadata()?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = std::fs::set_permissions(e.path(), perm);
    }
    Ok(())
}

/// Restore `name` from the entry into `out_dir`: hardlink when the store and
/// the output share a filesystem mount, otherwise copy. The restored file's
/// modification time is set to now so cargo's own freshness check, which the
/// next build still runs, sees an output newer than its inputs; on a
/// hardlink that is also the store file's last-use time.
pub fn restore(entry: &Path, name: &str, out_dir: &Path) -> std::io::Result<()> {
    let from = entry.join(name);
    let to = out_dir.join(name);
    let _ = std::fs::remove_file(&to);
    if std::fs::hard_link(&from, &to).is_err() {
        std::fs::copy(&from, &to)?;
        let mut perm = std::fs::metadata(&to)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&to, perm)?;
    }
    // Best effort: a read-only hardlinked inode cannot be opened for write,
    // so use the dedicated API where it is allowed.
    let _ = std::fs::File::options()
        .write(true)
        .open(&to)
        .and_then(|f| f.set_modified(std::time::SystemTime::now()));
    Ok(())
}
