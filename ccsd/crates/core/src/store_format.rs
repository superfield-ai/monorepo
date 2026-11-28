//! The store's format version (ADR 0010, "Store format").
//!
//! `store.format` in the store directory names the format of the records the
//! store holds. A build reads it before it reads anything else of the store,
//! and refuses a version above [`CURRENT`] by name
//! (`StoreFormatUnsupported`), so that it never reads records it does not
//! know. A file that does not parse is refused the same way. A store with no
//! file is version 1. A build writes [`CURRENT`] before it appends its first
//! record.
//!
//! Version 2 adds the records of a clear of incident blocks (journal, latch
//! and approval), the refused fence evidence and rejected incarnations of
//! `fence.log`, and the pending signing refusal counts. A build older than
//! version 2 does not read this file at all.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The file, in the store directory.
pub const FILE: &str = "store.format";
/// The newest format this build reads, and the one it writes.
pub const CURRENT: u64 = 2;
const PREFIX: &str = "ccsd-store-format ";
/// Longer than any file this module writes.
const MAX_LEN: u64 = 64;

/// The store's version, or `None` for one this build cannot read: above
/// [`CURRENT`] or not in the format. `Err` is a disk failure.
pub(crate) fn read(dir: &Path) -> io::Result<Option<u64>> {
    let mut text = Vec::new();
    match File::open(dir.join(FILE)) {
        Ok(f) => f.take(MAX_LEN).read_to_end(&mut text)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(1)),
        Err(e) => return Err(e),
    };
    let version = std::str::from_utf8(&text)
        .ok()
        .and_then(|t| t.strip_prefix(PREFIX)?.strip_suffix('\n'))
        .and_then(|v| v.parse::<u64>().ok());
    Ok(version.filter(|v| (1..=CURRENT).contains(v)))
}

/// Replaces `path` with `bytes`, durably: a crash leaves the old file or the
/// new one.
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("new");
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    match path.parent() {
        Some(dir) => File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

/// Writes [`CURRENT`] as the store's version.
pub(crate) fn stamp(dir: &Path) -> io::Result<()> {
    replace(&dir.join(FILE), format!("{PREFIX}{CURRENT}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_version_1_and_a_newer_or_damaged_one_is_unreadable() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read(d.path()).unwrap(), Some(1));
        stamp(d.path()).unwrap();
        assert_eq!(read(d.path()).unwrap(), Some(CURRENT));
        for text in [
            format!("{PREFIX}{}\n", CURRENT + 1),
            format!("{PREFIX}0\n"),
            format!("{PREFIX}2"),
            "2\n".into(),
            String::new(),
        ] {
            fs::write(d.path().join(FILE), &text).unwrap();
            assert_eq!(read(d.path()).unwrap(), None, "{text:?}");
        }
    }
}
