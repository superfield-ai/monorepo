//! The content-addressed store: `<root>/blobs/sha256/<hex>`.

use crate::digest::Digest;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

/// Why a blob could not be served or stored.
#[derive(Debug, PartialEq, Eq)]
pub enum StoreError {
    Missing(Digest),
    /// The bytes on disk hash to something else: tampered or corrupt.
    Mismatch {
        expected: Digest,
        actual: Digest,
    },
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Missing(d) => write!(f, "{d} is not in the store"),
            StoreError::Mismatch { expected, actual } => write!(
                f,
                "refused: content does not match {expected} (it hashes to {actual})"
            ),
            StoreError::Io(e) => f.write_str(e),
        }
    }
}

impl Store {
    pub fn new(root: &Path) -> Store {
        Store {
            root: root.to_path_buf(),
        }
    }

    pub fn path_of(&self, digest: &Digest) -> PathBuf {
        self.root.join("blobs").join("sha256").join(digest.hex())
    }

    pub fn has(&self, digest: &Digest) -> bool {
        self.path_of(digest).is_file()
    }

    /// The blob's path once its content is proven to match `digest`. Every
    /// read is checked, so a file changed after it was stored is refused
    /// rather than served.
    pub fn verified(&self, digest: &Digest) -> Result<PathBuf, StoreError> {
        let path = self.path_of(digest);
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::Missing(digest.clone()))
            }
            Err(e) => return Err(StoreError::Io(format!("{}: {e}", path.display()))),
        };
        let actual = Digest::of_reader(file)
            .map_err(|e| StoreError::Io(format!("{}: {e}", path.display())))?;
        if &actual != digest {
            return Err(StoreError::Mismatch {
                expected: digest.clone(),
                actual,
            });
        }
        Ok(path)
    }

    /// Open the blob and prove its content matches `digest` through the same
    /// open file, then rewind it. The caller reads the bytes that were
    /// hashed: a path swapped after the open cannot change them. Returns the
    /// file and its length. No path leaves this function.
    pub fn open_verified(&self, digest: &Digest) -> Result<(std::fs::File, u64), StoreError> {
        use std::io::{Seek, SeekFrom};
        let path = self.path_of(digest);
        let io = |e: std::io::Error| StoreError::Io(format!("{}: {e}", path.display()));
        let mut file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(StoreError::Missing(digest.clone()))
            }
            Err(e) => return Err(io(e)),
        };
        if !file.metadata().map_err(io)?.is_file() {
            return Err(StoreError::Missing(digest.clone()));
        }
        let actual = Digest::of_reader(&mut file).map_err(io)?;
        if &actual != digest {
            return Err(StoreError::Mismatch {
                expected: digest.clone(),
                actual,
            });
        }
        let len = file.seek(SeekFrom::End(0)).map_err(io)?;
        file.seek(SeekFrom::Start(0)).map_err(io)?;
        Ok((file, len))
    }

    /// Read a verified blob whole. For manifests, which are small.
    pub fn read_verified(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let path = self.verified(digest)?;
        std::fs::read(&path).map_err(|e| StoreError::Io(format!("{}: {e}", path.display())))
    }

    /// Store `bytes` under `digest` only if they hash to it. Written to a
    /// temporary file and renamed, so a reader never sees half a blob.
    pub fn put_verified(&self, digest: &Digest, bytes: &[u8]) -> Result<(), StoreError> {
        let actual = Digest::of(bytes);
        if &actual != digest {
            return Err(StoreError::Mismatch {
                expected: digest.clone(),
                actual,
            });
        }
        self.put_unchecked_after_verify(digest, |f| f.write_all(bytes))
    }

    /// Move a file already fetched to `staged` into the store, if it hashes
    /// to `digest`. The staged file is removed either way.
    pub fn adopt_verified(&self, digest: &Digest, staged: &Path) -> Result<(), StoreError> {
        let io = |e: std::io::Error| StoreError::Io(format!("{}: {e}", staged.display()));
        let actual = Digest::of_reader(std::fs::File::open(staged).map_err(io)?).map_err(io)?;
        if &actual != digest {
            let _ = std::fs::remove_file(staged);
            return Err(StoreError::Mismatch {
                expected: digest.clone(),
                actual,
            });
        }
        let dest = self.path_of(digest);
        std::fs::create_dir_all(dest.parent().unwrap()).map_err(io)?;
        std::fs::rename(staged, &dest).map_err(io)
    }

    fn put_unchecked_after_verify(
        &self,
        digest: &Digest,
        write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    ) -> Result<(), StoreError> {
        let dest = self.path_of(digest);
        let io = |e: std::io::Error| StoreError::Io(format!("{}: {e}", dest.display()));
        let dir = dest.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(io)?;
        let tmp = dir.join(format!(".{}.tmp-{}", digest.hex(), std::process::id()));
        let mut f = std::fs::File::create(&tmp).map_err(io)?;
        write(&mut f).map_err(io)?;
        f.sync_all().map_err(io)?;
        std::fs::rename(&tmp, &dest).map_err(io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-oci-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn content_that_does_not_match_its_digest_is_never_stored() {
        let store = Store::new(&scratch("put"));
        let right = Digest::of(b"layer");
        assert!(matches!(
            store.put_verified(&right, b"not the layer"),
            Err(StoreError::Mismatch { .. })
        ));
        assert!(!store.has(&right));
        store.put_verified(&right, b"layer").unwrap();
        assert_eq!(store.read_verified(&right).unwrap(), b"layer");
    }

    #[test]
    fn a_blob_changed_after_it_was_stored_is_refused_on_read() {
        let store = Store::new(&scratch("tamper"));
        let d = Digest::of(b"layer");
        store.put_verified(&d, b"layer").unwrap();
        std::fs::write(store.path_of(&d), b"tampered").unwrap();
        let err = store.verified(&d).unwrap_err();
        assert!(err
            .to_string()
            .starts_with(&format!("refused: content does not match {d}")));
    }
}
