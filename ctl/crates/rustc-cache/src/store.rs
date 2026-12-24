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
/// The dep-info output. Cargo reads it the moment the wrapper exits, so a
/// stored one is turned back into the restoring side's paths
/// (`ci-host-store-keys-match-paths`).
pub(crate) const DEP_INFO: &str = ".d";

/// `ci-library-cache-size`: libraries and metadata compress to about a
/// quarter of their size (measured: rlib 22%, rmeta 33% at level 3, 22 ms to
/// restore the largest) so a compressed entry stores `<name>.zst`; small
/// files stay raw. `FORGE_RUSTC_CACHE_COMPRESS=0` stores raw, which also lets
/// a restore hardlink on one mount.
pub const COMPRESSED_SUFFIX: &str = ".zst";
pub const COMPRESS_MIN_BYTES: u64 = 16 * 1024;
pub const COMPRESS_LEVEL: i32 = 3;

/// `rustc-cache-restore-by-link`: a compressed entry can only be restored
/// by decompressing into a fresh file, which costs the target dir the full
/// size of every artifact. Unset (auto), an entry is stored raw when the
/// store and the target dir share a filesystem, so a restore links it and a
/// second worktree adds almost nothing. When they are on different
/// filesystems no link is possible, so compression saves the store's space.
/// `FORGE_RUSTC_CACHE_COMPRESS=1` always compresses and `=0` never does.
fn compress_enabled(store: &Path, out_dir: &Path) -> bool {
    match std::env::var("FORGE_RUSTC_CACHE_COMPRESS").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => !same_device(store, out_dir),
    }
}

fn same_device(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev(),
        _ => false,
    }
}

/// How one artifact reached the target dir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restored {
    Reflink,
    Hardlink,
    Copy,
    /// Decompressed from a `.zst` entry: a fresh file, same disk cost as a copy.
    Decompress,
}

/// Per-build restore counts, the `restore` event field (`reflink=1,hardlink=2,copy=0`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RestoreCounts {
    pub reflink: u64,
    pub hardlink: u64,
    pub copy: u64,
}

impl RestoreCounts {
    pub fn add(&mut self, r: Restored) {
        match r {
            Restored::Reflink => self.reflink += 1,
            Restored::Hardlink => self.hardlink += 1,
            Restored::Copy | Restored::Decompress => self.copy += 1,
        }
    }

    pub fn field(&self) -> String {
        format!(
            "reflink={},hardlink={},copy={}",
            self.reflink, self.hardlink, self.copy
        )
    }

    pub fn parse(field: &str) -> Self {
        let mut c = RestoreCounts::default();
        for kv in field.split(',') {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            let v: u64 = v.parse().unwrap_or(0);
            match k {
                "reflink" => c.reflink += v,
                "hardlink" => c.hardlink += v,
                "copy" => c.copy += v,
                _ => {}
            }
        }
        c
    }
}

/// `FORGE_RUSTC_CACHE_RESTORE=copy` turns linking off: every restore is a
/// plain copy (the defeat run of `rustc-cache-restore-by-link`).
fn link_enabled() -> bool {
    std::env::var("FORGE_RUSTC_CACHE_RESTORE").as_deref() != Ok("copy")
}

/// True when `name` is one plain file name, so joined to a directory it
/// names a file in that directory. `..`, an absolute path, or any separator
/// would let a store entry write or delete a file outside the out-dir.
pub fn plain_output_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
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
        // `loop-compile-store-read-only-for-hand-runs`: an entry is data a
        // writer of the store chose. An output name joined to the out-dir
        // must stay in it, so an entry naming anything but one plain file is
        // absent: the compile runs, and `insert` replaces it in the own
        // store. A read-only store's entry is never removed.
        if !meta.outputs.iter().all(|o| plain_output_name(o)) {
            return None;
        }
        if meta.outputs.iter().all(|o| stored_name(&dir, o).is_some()) {
            Some((meta, dir))
        } else {
            None
        }
    }

    /// Remove the entry for `key` (it was found untrustworthy).
    pub fn invalidate(&self, key: &str) {
        let dir = self.entry_dir(key);
        let _ = make_writable_tree(&dir);
        let _ = std::fs::remove_dir_all(&dir);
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
        self.insert_stamped(key, out_dir, meta, source, None)
    }

    /// [`Store::insert`], with the entry's last-use time set to `stamp`
    /// before the entry is visible (`rustc-cache-free-by-reference`): any use
    /// after that moves the time, so a use nobody recorded shows.
    pub fn insert_stamped(
        &self,
        key: &str,
        out_dir: &Path,
        meta: &Meta,
        source: &dyn Fn(&str) -> Option<PathBuf>,
        stamp: Option<std::time::SystemTime>,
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
                let to = if compress_enabled(&self.root, out_dir) && len >= COMPRESS_MIN_BYTES {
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
            if let Some(stamp) = stamp {
                std::fs::File::open(tmp.join(META))?.set_modified(stamp)?;
            }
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

pub(crate) fn set_readonly(p: &Path) -> std::io::Result<()> {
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

/// `rustc-cache-writable-store-files-never-heal`: the error a restore
/// returns for a store file that is not read-only. A hardlinked restore
/// shares the store file's inode, so a `chmod` in a target dir reaches it.
#[derive(Debug)]
pub struct WritableStoreFile(pub PathBuf);

impl std::fmt::Display for WritableStoreFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "store file {} is writable", self.0.display())
    }
}

impl std::error::Error for WritableStoreFile {}

/// The kind of a failed restore, the sixth field of a `restore-failed`
/// event: `writable` (a store file someone made writable), `not-found` (the
/// entry moved away, as eviction does), `invalid` (an output name that is
/// not one plain file name) or `io` (anything else).
pub fn failure_kind(e: &std::io::Error) -> &'static str {
    if e.get_ref()
        .is_some_and(|r| r.downcast_ref::<WritableStoreFile>().is_some())
    {
        return "writable";
    }
    match e.kind() {
        std::io::ErrorKind::NotFound => "not-found",
        std::io::ErrorKind::InvalidData => "invalid",
        _ => "io",
    }
}

/// True when any stored output of the entry directory `dir` is writable.
/// Store files are written read-only; a writable one was changed through a
/// link and the entry can no longer be trusted.
pub fn has_writable_output(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten().any(|f| {
            f.file_name() != META
                && f.metadata()
                    .is_ok_and(|m| m.is_file() && !m.permissions().readonly())
        })
    })
}

/// Restore `name` from the entry into `out_dir`: a reflink where the
/// filesystem supports it, else a hardlink on one mount, else a copy. A file
/// with its own inode gets the time now. A hardlink keeps the store file's
/// time: another build dir shares that inode, and a linker reading it there
/// stops when the time moves. Cargo's freshness check needs one new output
/// per crate, which [`time_carrier`] picks and [`restore_copy`] writes.
///
/// A hardlink shares the store file's inode, so the store file is read-only.
/// If it is not (someone made it writable through a link), the entry is
/// refused with `InvalidData` rather than handed out.
pub fn restore(entry: &Path, name: &str, out_dir: &Path) -> std::io::Result<Restored> {
    restore_from(entry, name, out_dir, true)
}

/// [`restore`] from a store this process must never change
/// (`ci-uses-host-compile-store`): never a hardlink, so nothing written to
/// the output, its mode or its times reaches the store's file. A reflink is
/// allowed: it is a separate inode.
pub fn restore_copy(entry: &Path, name: &str, out_dir: &Path) -> std::io::Result<Restored> {
    restore_from(entry, name, out_dir, false)
}

/// The one output of an entry a restore must give its own inode and the time
/// now (`rustc-cache-restore-changes-files-a-linker-reads`). Cargo takes the
/// newest of a crate's outputs and wants it no older than its dependencies'
/// outputs, among them a build script's, which every build dir writes new.
/// The smallest output costs the least disk: for a library the `.rmeta`,
/// which no linker reads.
///
/// Nothing cheaper holds up (cargo 1.98.1, `check_filesystem`). The dep-info
/// file cannot carry the time: cargo does not count it as an output. Copying
/// only when the stored time is too old still copies every crate downstream
/// of a build script, and `cargo check` sets the time of its `.rmeta` itself,
/// so a linked one would never be safe there. `rustc-cache.md` has the sizes.
pub fn time_carrier<'a>(entry: &Path, outputs: &'a [String]) -> Option<&'a str> {
    outputs
        .iter()
        .filter(|name| !name.ends_with(DEP_INFO))
        .min_by_key(|name| {
            stored_name(entry, name)
                .and_then(|p| std::fs::metadata(p).ok())
                .map_or(u64::MAX, |m| m.len())
        })
        .map(String::as_str)
}

/// Share `from`'s bytes with the empty file `to` (`FICLONE`). False when the
/// filesystem or the mount pair does not support it.
pub(crate) fn reflink(from: &std::fs::File, to: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    const FICLONE: libc::c_ulong = 0x4004_9409;
    // SAFETY: both descriptors are open for the duration of the call.
    unsafe { libc::ioctl(to.as_raw_fd(), FICLONE, from.as_raw_fd()) == 0 }
}

/// Clone `from` into a new file `to`. Fails, leaving nothing, when that is
/// not supported.
fn reflink_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let src = std::fs::File::open(from)?;
    let dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    if reflink(&src, &dst) {
        return Ok(());
    }
    drop(dst);
    let _ = std::fs::remove_file(to);
    Err(std::io::ErrorKind::Unsupported.into())
}

fn restore_from(
    entry: &Path,
    name: &str,
    out_dir: &Path,
    allow_hardlink: bool,
) -> std::io::Result<Restored> {
    // Defence in depth behind `Store::lookup`: never join a name that could
    // leave the out-dir (`../x` would write outside it, `/abs/x` be deleted).
    if !plain_output_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("store output name {name:?} is not one plain file name"),
        ));
    }
    let to = out_dir.join(name);
    let _ = std::fs::remove_file(&to);
    let compressed = entry.join(format!("{name}{COMPRESSED_SUFFIX}"));
    if compressed.is_file() {
        // A compressed entry is decompressed into a fresh file: there is
        // nothing to link, and nothing a later in-place write could reach.
        let mut dec = zstd::stream::Decoder::new(std::fs::File::open(&compressed)?)?;
        let mut out = std::fs::File::create(&to)?;
        std::io::copy(&mut dec, &mut out)?;
        out.set_modified(std::time::SystemTime::now())?;
        return Ok(Restored::Decompress);
    }
    let from = entry.join(name);
    let link = link_enabled();
    if link && !std::fs::metadata(&from)?.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            WritableStoreFile(from),
        ));
    }
    let how = if link && reflink_file(&from, &to).is_ok() {
        Restored::Reflink
    } else if link && allow_hardlink && std::fs::hard_link(&from, &to).is_ok() {
        Restored::Hardlink
    } else {
        std::fs::copy(&from, &to)?;
        let mut perm = std::fs::metadata(&to)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(&to, perm)?;
        Restored::Copy
    };
    if how == Restored::Reflink {
        // The clone is its own inode and may be read-only like its source.
        let mut perm = std::fs::metadata(&to)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = std::fs::set_permissions(&to, perm);
    }
    if how != Restored::Hardlink {
        let _ = std::fs::File::open(&to).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    }
    Ok(how)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_plain_file_name_is_an_output_name() {
        for good in ["libfoo-1a2b.rlib", "foo-1a2b.d", ".hidden", "a..b"] {
            assert!(plain_output_name(good), "{good}");
        }
        for bad in ["", ".", "..", "../x", "/tmp/x", "a/b", "deps/../../x"] {
            assert!(!plain_output_name(bad), "{bad}");
        }
    }

    #[test]
    fn restore_refuses_a_parent_or_absolute_name_and_touches_nothing() {
        let dir = std::env::temp_dir().join(format!("forge-rc-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (entry, out) = (dir.join("store/entries/ab/abkey"), dir.join("t/out"));
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        // The files an unchecked join would reach through each name.
        std::fs::write(dir.join("store/entries/ab/x"), b"planted").unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        for name in ["../x", victim.to_str().unwrap()] {
            let e = restore(&entry, name, &out).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{name}");
        }
        assert!(
            !dir.join("t/x").exists(),
            "a restore wrote outside the out-dir"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_restore_names_its_kind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("forge-rc-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (entry, out) = (dir.join("entry"), dir.join("out"));
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(entry.join("libw.rlib"), b"w").unwrap();
        std::fs::set_permissions(
            entry.join("libw.rlib"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(has_writable_output(&entry));
        let kind = |name: &str| failure_kind(&restore_copy(&entry, name, &out).unwrap_err());
        assert_eq!(kind("libw.rlib"), "writable");
        assert_eq!(kind("libgone.rlib"), "not-found");
        assert_eq!(kind("../x"), "invalid");
        std::fs::set_permissions(
            entry.join("libw.rlib"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        assert!(!has_writable_output(&entry));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `rustc-cache-restore-changes-files-a-linker-reads`: two build dirs
    /// restored by hard link share one inode. A linker that has the first
    /// dir's library open compares its modification time and stops when it
    /// moved, so the second restore must leave that time alone.
    #[test]
    fn a_second_linked_restore_leaves_the_first_dirs_time_alone() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("forge-rc-two-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (entry, one, two) = (dir.join("entry"), dir.join("one"), dir.join("two"));
        for d in [&entry, &one, &two] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (name, stored) = ("libx.rlib", entry.join("libx.rlib"));
        std::fs::write(&stored, b"library").unwrap();
        std::fs::set_permissions(&stored, std::fs::Permissions::from_mode(0o444)).unwrap();
        let first = restore(&entry, name, &one).unwrap();
        let before = std::fs::metadata(one.join(name)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let second = restore(&entry, name, &two).unwrap();
        let after = std::fs::metadata(one.join(name)).unwrap();
        assert_eq!(first, second);
        if second == Restored::Hardlink {
            let shared = std::fs::metadata(two.join(name)).unwrap().ino();
            assert_eq!(after.ino(), shared, "a hard link shares the inode");
        }
        assert_eq!(
            before.modified().unwrap(),
            after.modified().unwrap(),
            "the second restore changed the first dir's file"
        );
        assert_eq!(before.mode(), after.mode());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
