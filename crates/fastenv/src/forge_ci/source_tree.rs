//! What a step can learn about its source folder without opening a file, as digests.
//!
//! A `stat`, a `readlink`, an existence check, a failed lookup and a directory listing all answer from the tree's
//! names and metadata. So their answers are the same in two folders with the same [`Tree::shape`], whichever of them
//! the step asked. Nothing has to watch the calls. The shape is whole-tree: a new or resized file anywhere changes it.

use std::ffi::CString;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Two readings of one folder's names and metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// Every name with its kind, mode, owner, link count, size and link target. The same for an equal folder elsewhere.
    pub shape: String,
    /// The shape with each inode and its change times. It moves when anything in this folder is written, also through
    /// a mapping or another name of the file, which inotify does not report.
    pub stamp: String,
}

/// Read the folder `source`. An entry whose answers the shape cannot hold is an error: an extended attribute, or a
/// socket, a pipe or a device.
pub fn read(source: &Path) -> io::Result<Tree> {
    let (mut shape, mut stamp) = (Sha256::new(), Sha256::new());
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let dir = source.join(&rel);
        entry(
            &dir,
            &rel,
            &std::fs::symlink_metadata(&dir)?,
            &mut shape,
            &mut stamp,
        )?;
        let mut names = std::fs::read_dir(&dir)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        for name in names {
            let (path, rel) = (dir.join(&name), rel.join(&name));
            let md = std::fs::symlink_metadata(&path)?;
            if md.is_dir() {
                pending.push(rel);
            } else {
                entry(&path, &rel, &md, &mut shape, &mut stamp)?;
            }
        }
    }
    Ok(Tree {
        shape: hex(shape),
        stamp: hex(stamp),
    })
}

fn entry(
    path: &Path,
    rel: &Path,
    md: &Metadata,
    shape: &mut Sha256,
    stamp: &mut Sha256,
) -> io::Result<()> {
    let kind = md.file_type();
    if kind.is_socket() || kind.is_fifo() || kind.is_block_device() || kind.is_char_device() {
        return Err(io::Error::other(format!(
            "{} is not a file, a folder or a link",
            rel.display()
        )));
    }
    if has_attributes(path)? {
        return Err(io::Error::other(format!(
            "{} has an extended attribute",
            rel.display()
        )));
    }
    let mut row = Vec::new();
    field(&mut row, rel.as_os_str().as_bytes());
    // A folder's own size and link count depend on the filesystem's history, not on what it holds.
    let (links, size) = if md.is_dir() {
        (0, 0)
    } else {
        (md.nlink(), md.size())
    };
    for n in [
        u64::from(md.mode()),
        u64::from(md.uid()),
        u64::from(md.gid()),
        links,
        size,
    ] {
        field(&mut row, &n.to_le_bytes());
    }
    if kind.is_symlink() {
        field(&mut row, std::fs::read_link(path)?.as_os_str().as_bytes());
    }
    shape.update((row.len() as u64).to_le_bytes());
    shape.update(&row);
    stamp.update((row.len() as u64).to_le_bytes());
    stamp.update(&row);
    for n in [
        md.ino() as i64,
        md.mtime(),
        md.mtime_nsec(),
        md.ctime(),
        md.ctime_nsec(),
    ] {
        stamp.update(n.to_le_bytes());
    }
    Ok(())
}

/// The digest of the contents of `paths` in `source`. A path that ends in a slash is a folder, and the shape holds it.
pub fn contents(source: &Path, paths: &[String]) -> io::Result<String> {
    let mut all = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    for path in paths.iter().filter(|p| !p.ends_with('/')) {
        let full = source.join(path);
        if !std::fs::symlink_metadata(&full)?.is_file() {
            return Err(io::Error::other(format!("{path} is not a plain file")));
        }
        let mut file = File::open(&full)?;
        let mut one = Sha256::new();
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => one.update(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        all.update((path.len() as u64).to_le_bytes());
        all.update(path.as_bytes());
        all.update(one.finalize());
    }
    Ok(hex(all))
}

fn field(row: &mut Vec<u8>, bytes: &[u8]) {
    row.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    row.extend_from_slice(bytes);
}

fn hex(h: Sha256) -> String {
    let digest = h.finalize();
    let text: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{text}")
}

fn has_attributes(path: &Path) -> io::Result<bool> {
    let c = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c` is NUL-terminated. A null list of size zero only asks how long the list is.
    let n = unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) };
    if n >= 0 {
        return Ok(n > 0);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOTSUP) {
        Ok(false)
    } else {
        Err(e)
    }
}
