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

/// `ci-library-cache-size`: libraries and metadata compress to about a
/// quarter of their size (measured: rlib 22%, rmeta 33% at level 3, 22 ms to
/// restore the largest) so a compressed entry stores `<name>.zst`; small
/// files stay raw. `FORGE_RUSTC_CACHE_COMPRESS=0` stores raw, which also lets
/// a restore hardlink on one mount.
pub const COMPRESSED_SUFFIX: &str = ".zst";
pub const COMPRESS_MIN_BYTES: u64 = 16 * 1024;
pub const COMPRESS_LEVEL: i32 = 3;

fn compress_enabled() -> bool {
    std::env::var("FORGE_RUSTC_CACHE_COMPRESS")
        .map(|v| v != "0")
        .unwrap_or(true)
}

/// The file in `entry` holding output `name`: compressed or raw.
fn stored_name(entry: &Path, name: &str) -> Option<PathBuf> {
    let z = entry.join(format!("{name}{COMPRESSED_SUFFIX}"));
    if z.is_file() {
        return Some(z);
    }
    let raw = entry.join(name);
    raw.is_file().then_some(raw)
}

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
        if meta.outputs.iter().all(|o| stored_name(&dir, o).is_some()) {
            Some((meta, dir))
        } else {
            None
        }
    }

    /// Store `files` (already written by rustc in `out_dir`) under `key`.
    /// Returns the bytes stored, or `Ok(0)` when another process stored the
    /// same key first.
    ///
    /// `source(name)` names a file to store in place of `out_dir/name`:
    /// `ci-host-store-keys-match-paths` stores a path-independent dep-info
    /// while the copy cargo is about to read keeps this side's own paths.
    pub fn insert(
        &self,
        key: &str,
        out_dir: &Path,
        meta: &Meta,
        source: &dyn Fn(&str) -> Option<PathBuf>,
    ) -> std::io::Result<u64> {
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
                let from = source(name).unwrap_or_else(|| out_dir.join(name));
                let len = std::fs::metadata(&from)?.len();
                let to = if compress_enabled() && len >= COMPRESS_MIN_BYTES {
                    let to = tmp.join(format!("{name}{COMPRESSED_SUFFIX}"));
                    let mut src = std::fs::File::open(&from)?;
                    let dst = std::fs::File::create(&to)?;
                    let mut enc = zstd::stream::Encoder::new(dst, COMPRESS_LEVEL)?;
                    std::io::copy(&mut src, &mut enc)?;
                    enc.finish()?;
                    to
                } else {
                    let to = tmp.join(name);
                    std::fs::copy(&from, &to)?;
                    to
                };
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
    restore_from(entry, name, out_dir, true)
}

/// [`restore`] from a store this process must never change
/// (`ci-uses-host-compile-store`): always a fresh copy, never a hardlink,
/// so nothing written to the output, its mode or its times reaches the
/// store's file.
pub fn restore_copy(entry: &Path, name: &str, out_dir: &Path) -> std::io::Result<()> {
    restore_from(entry, name, out_dir, false)
}

fn restore_from(entry: &Path, name: &str, out_dir: &Path, link: bool) -> std::io::Result<()> {
    let to = out_dir.join(name);
    let _ = std::fs::remove_file(&to);
    let compressed = entry.join(format!("{name}{COMPRESSED_SUFFIX}"));
    if compressed.is_file() {
        // A compressed entry is decompressed into a fresh file: there is
        // nothing to hardlink, and nothing a later in-place write could reach.
        let mut dec = zstd::stream::Decoder::new(std::fs::File::open(&compressed)?)?;
        let mut out = std::fs::File::create(&to)?;
        std::io::copy(&mut dec, &mut out)?;
        out.set_modified(std::time::SystemTime::now())?;
        return Ok(());
    }
    let from = entry.join(name);
    if !link || std::fs::hard_link(&from, &to).is_err() {
        std::fs::copy(&from, &to)?;
        let mut perm = std::fs::metadata(&to)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&to, perm)?;
    }
    // Opened read-only on purpose: the owner may set the times through a
    // read-only descriptor, and a hardlinked store file cannot be opened for
    // write at all.
    let _ = std::fs::File::open(&to).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    Ok(())
}
