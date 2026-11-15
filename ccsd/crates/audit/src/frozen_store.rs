//! The verifier's persisted frozen heights (ADR 0023, feature
//! `ccsd-m5-verifier-alarm-persisted-heights`).
//!
//! One file, `frozen-heights`, in the verifier's own 0700 directory. Each line
//! is `STORE_HEX INCARNATION EPOCH HEIGHT`. The last line is `sha256 HEX` of
//! the lines before it, so a damaged file is detected. A write goes to a
//! temporary file, is synced, renamed over the file, and the directory is
//! synced, all under an exclusive lock, so two handles in one process or two
//! processes never interleave. A missing or damaged file is an error that
//! names the file. It is never read as "no heights". A first start creates the
//! empty file only when the operator asks for it (`init`).

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::sink::{hex, unhex, StreamId};

pub const FILE_NAME: &str = "frozen-heights";

pub struct FrozenStore {
    dir: PathBuf,
}

struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl FrozenStore {
    /// The directory must exist, be 0700 and be ours. With `init`, an absent
    /// file is created empty. Without it, an absent file is an error at the
    /// first read.
    pub fn open(dir: &Path, init: bool) -> Result<Self, String> {
        let me = Self {
            dir: dir.to_path_buf(),
        };
        let md = std::fs::metadata(dir)
            .map_err(|e| format!("frozen heights directory {}: {e}", dir.display()))?;
        if !md.is_dir() || md.permissions().mode() & 0o777 != 0o700 {
            return Err(format!(
                "frozen heights directory {} is not a 0700 directory",
                dir.display()
            ));
        }
        if md.uid() != unsafe { libc::geteuid() } {
            return Err(format!(
                "frozen heights directory {} is not ours",
                dir.display()
            ));
        }
        if init {
            let _lock = me.lock()?;
            if !me.path().exists() {
                me.write(&HashMap::new())?;
            }
        }
        Ok(me)
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    fn err(&self, why: impl std::fmt::Display) -> String {
        format!("frozen heights file {}: {why}", self.path().display())
    }

    fn lock(&self) -> Result<Lock, String> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.dir.join("frozen-heights.lock"))
            .map_err(|e| self.err(format!("lock: {e}")))?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(self.err("lock failed"));
        }
        Ok(Lock(f))
    }

    /// The heights on disk. A missing, unreadable or damaged file is an error.
    pub fn load(&self) -> Result<HashMap<StreamId, u64>, String> {
        let text = std::fs::read_to_string(self.path()).map_err(|e| self.err(e))?;
        let (body, last) = match text.trim_end_matches('\n').rsplit_once('\n') {
            Some((b, l)) => (format!("{b}\n"), l.to_string()),
            None => (String::new(), text.trim_end_matches('\n').to_string()),
        };
        let want = last
            .strip_prefix("sha256 ")
            .ok_or_else(|| self.err("no checksum line"))?;
        if hex(&Sha256::digest(body.as_bytes())) != want {
            return Err(self.err("checksum does not match"));
        }
        let mut m = HashMap::new();
        for line in body.lines() {
            let p: Vec<&str> = line.split(' ').collect();
            let parsed = (p.len() == 4)
                .then(|| unhex(p[0]).and_then(|b| <[u8; 16]>::try_from(b).ok()))
                .flatten()
                .zip(p.get(1).and_then(|v| v.parse::<u64>().ok()))
                .zip(p.get(2).and_then(|v| v.parse::<u64>().ok()))
                .zip(p.get(3).and_then(|v| v.parse::<u64>().ok()));
            let Some((((store_id, incarnation), epoch), height)) = parsed else {
                return Err(self.err("a line does not parse"));
            };
            m.insert(
                StreamId {
                    store_id,
                    incarnation,
                    epoch,
                },
                height,
            );
        }
        Ok(m)
    }

    fn write(&self, m: &HashMap<StreamId, u64>) -> Result<(), String> {
        let mut rows: Vec<_> = m.iter().collect();
        rows.sort();
        let mut body = String::new();
        for (s, h) in rows {
            body.push_str(&format!(
                "{} {} {} {}\n",
                hex(&s.store_id),
                s.incarnation,
                s.epoch,
                h
            ));
        }
        let sum = hex(&Sha256::digest(body.as_bytes()));
        body.push_str(&format!("sha256 {sum}\n"));
        let tmp = self.dir.join("frozen-heights.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| self.err(format!("write: {e}")))?;
        f.write_all(body.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| self.err(format!("write: {e}")))?;
        std::fs::rename(&tmp, self.path()).map_err(|e| self.err(format!("rename: {e}")))?;
        File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| self.err(format!("sync directory: {e}")))
    }

    /// Freezes each `(stream, height)` not yet frozen, persists the file
    /// before returning, and returns every frozen height. An existing height
    /// is never lowered or raised.
    pub fn freeze(&self, seen: &[(StreamId, u64)]) -> Result<HashMap<StreamId, u64>, String> {
        let _lock = self.lock()?;
        let mut m = self.load()?;
        let mut changed = false;
        for (s, h) in seen {
            if !m.contains_key(s) {
                m.insert(*s, *h);
                changed = true;
            }
        }
        if changed {
            self.write(&m)?;
        }
        Ok(m)
    }

    /// Test-only: the defeat run. Writes the empty file, so every height is
    /// frozen anew at the next scan.
    #[cfg(feature = "test-reset-heights")]
    pub fn test_reset(&self) -> Result<(), String> {
        let _lock = self.lock()?;
        self.write(&HashMap::new())
    }
}
