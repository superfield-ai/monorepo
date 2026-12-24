//! Asks the host filesystem whether a file of the compile store can be reflinked into a build folder.
//!
//! The probe is one real `FICLONE`: a stored file, opened read-only, into an unnamed file of the build folder.
//! The unnamed file has no name (`O_TMPFILE`), so nothing is left behind, and the store is never written.
//!
//! It runs on the host, on the two volumes' data directories. A job sees the same two directories as two bind
//! mounts. Linux refused a clone between two mounts of one filesystem until 5.18, so on an older kernel a clone
//! that works on the host says nothing about the job, and the answer is [`Reflink::Unknown`].

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The first kernel that clones between two mounts of one filesystem.
const CROSS_MOUNT_CLONE: (u32, u32) = (5, 18);
/// How many directory entries the search for a stored file reads before it gives up.
const MAX_ENTRIES: usize = 8192;
/// A file of at least one block. A smaller one may be stored inline, which some filesystems do not clone.
const WANTED_LEN: u64 = 4096;

/// What the probe learned. Only [`Reflink::Yes`] lets a consumer count a cache hit as free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reflink {
    /// The kernel cloned a stored file into the build folder, and it does so between two mounts.
    Yes,
    /// The kernel said that these two directories cannot share a file's blocks.
    No(String),
    /// The probe could not tell. Count every hit as a copy at full size.
    Unknown(String),
}

/// Ask once. Neither directory is changed. `store` and `build` are the volumes' data directories on the host.
pub fn probe(store: &Path, build: &Path) -> Reflink {
    match clone_once(store, build) {
        Ok(()) => match kernel_version() {
            Some(v) if v >= CROSS_MOUNT_CLONE => Reflink::Yes,
            Some((major, minor)) => Reflink::Unknown(format!(
                "a clone works on the host, and kernel {major}.{minor} refuses one between a job's two mounts"
            )),
            None => Reflink::Unknown(
                "a clone works on the host, and the kernel version could not be read".to_string(),
            ),
        },
        Err(answer) => answer,
    }
}

fn unknown(what: &str, path: &Path, e: &io::Error) -> Reflink {
    Reflink::Unknown(format!("{what} {}: {e}", path.display()))
}

fn clone_once(store: &Path, build: &Path) -> Result<(), Reflink> {
    let dir = |path: &Path| match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok((m.dev(), m.ino())),
        Ok(_) => Err(Reflink::Unknown(format!(
            "{} is not a directory",
            path.display()
        ))),
        Err(e) => Err(unknown("cannot read", path, &e)),
    };
    if dir(store)? == dir(build)? {
        return Err(Reflink::Unknown(
            "the store and the build folder are one directory".to_string(),
        ));
    }
    let source_path = stored_file(store)?;
    let source = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&source_path)
        .map_err(|e| unknown("cannot open the stored file", &source_path, &e))?;
    let len = regular_len(&source)
        .map_err(|e| unknown("cannot read the stored file", &source_path, &e))?
        .ok_or_else(|| Reflink::Unknown("the stored file changed under the probe".to_string()))?;
    let target = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_TMPFILE)
        .open(build)
        .map_err(|e| unknown("cannot make an unnamed file in", build, &e))?;
    // SAFETY: both descriptors are open for the length of the call, and FICLONE takes a descriptor by value.
    let done = unsafe { libc::ioctl(target.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
    if done != 0 {
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            // Two filesystems, or one that shares no blocks. Every other error (a quota, a full disk, a file the
            // filesystem will not clone) says nothing about the next file.
            Some(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOTTY) => {
                Reflink::No(format!("the filesystem refuses a clone: {e}"))
            }
            _ => Reflink::Unknown(format!("the clone failed: {e}")),
        });
    }
    match target.metadata() {
        Ok(m) if m.len() >= len => Ok(()),
        Ok(m) => Err(Reflink::Unknown(format!(
            "the clone holds {} bytes of {len}",
            m.len()
        ))),
        Err(e) => Err(unknown("cannot read the clone in", build, &e)),
    }
}

/// The length of a regular, non-empty file.
fn regular_len(file: &File) -> io::Result<Option<u64>> {
    let m = file.metadata()?;
    Ok((m.is_file() && m.len() > 0).then_some(m.len()))
}

/// A stored file to clone: the first of at least one block, else any that is not empty. Links are not followed.
fn stored_file(store: &Path) -> Result<PathBuf, Reflink> {
    let mut dirs = VecDeque::from([store.to_path_buf()]);
    let mut small = None;
    let mut seen = 0usize;
    'walk: while let Some(dir) = dirs.pop_front() {
        let entries = std::fs::read_dir(&dir).map_err(|e| unknown("cannot list", &dir, &e))?;
        for entry in entries {
            seen += 1;
            if seen > MAX_ENTRIES {
                break 'walk;
            }
            // An entry that a writer removed meanwhile is not an answer.
            let Ok(entry) = entry else { continue };
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push_back(entry.path());
            } else if meta.is_file() && meta.len() >= WANTED_LEN {
                return Ok(entry.path());
            } else if meta.is_file() && meta.len() > 0 && small.is_none() {
                small = Some(entry.path());
            }
        }
    }
    small.ok_or_else(|| {
        Reflink::Unknown(format!(
            "{} holds no file to clone, so nothing was tried",
            store.display()
        ))
    })
}

/// The running kernel's major and minor version.
fn kernel_version() -> Option<(u32, u32)> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    let mut parts = release.trim().split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}
