//! A short per-test directory for a test's Unix socket
//! (`unix-socket-path-too-long-in-worktrees`).
//!
//! `std`'s `UnixListener::bind` refuses a path past [`MAX_SUN_PATH`] bytes
//! ("path must be shorter than SUN_LEN"). A scratch directory under a worktree,
//! a `CARGO_TARGET_TMPDIR`, or a `$TMPDIR` inside the checkout puts the socket
//! well past that, so melt's test sockets come from here instead. ctl has its
//! own copy in `forge_uds::test_socket`: the products share no crate.
//! The directory is made under the first short base that fits:
//! `$HOME/tmp`, then `$XDG_RUNTIME_DIR`, then `$TMPDIR`. Never `/tmp` or
//! another root directory (no-root-directory rule, docs/engineering-strategy.md).
//! When no base fits, [`SocketDir::new`] fails by name with every path tried
//! and its length.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Longest path `sun_path` takes: 108 bytes less the terminating NUL.
pub const MAX_SUN_PATH: usize = 107;

/// The helper's name in its refusals, so a failing test names what to fix.
pub const HELPER: &str = "melt_test::socket::SocketDir";

/// The longest socket file name a caller may pass to [`SocketDir::new`].
const LONGEST_NAME: &str = "longest-socket-name.sock";

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A fresh directory for one test's sockets, removed on drop.
#[derive(Debug)]
pub struct SocketDir(PathBuf);

impl SocketDir {
    /// A new directory under the first base in [`bases`] where `name` fits.
    pub fn new(name: &str) -> Result<SocketDir, String> {
        SocketDir::under(&bases(), name)
    }

    /// A new directory under the first of `bases` where `name` fits the limit.
    pub fn under(bases: &[PathBuf], name: &str) -> Result<SocketDir, String> {
        if name.len() > LONGEST_NAME.len() {
            return Err(format!(
                "{HELPER}: socket name {name:?} is {} bytes, keep it at most {}",
                name.len(),
                LONGEST_NAME.len()
            ));
        }
        let leaf = format!(
            "melt-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut tried = Vec::new();
        for base in bases {
            let dir = base.join(&leaf);
            let socket = dir.join(name);
            let len = socket.as_os_str().len();
            if len > MAX_SUN_PATH {
                tried.push(format!("{} ({len} bytes)", socket.display()));
                continue;
            }
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("{HELPER}: cannot create {}: {e}", dir.display()))?;
            return Ok(SocketDir(dir));
        }
        Err(format!(
            "{HELPER}: every socket path is longer than SUN_LEN allows ({MAX_SUN_PATH} bytes): {}",
            if tried.is_empty() {
                "no base directory is set ($HOME, $XDG_RUNTIME_DIR, $TMPDIR)".to_string()
            } else {
                tried.join(", ")
            }
        ))
    }

    /// The socket `name` inside this directory.
    pub fn socket(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl std::ops::Deref for SocketDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The base directories tried, in order: `$HOME/tmp`, `$XDG_RUNTIME_DIR`,
/// `$TMPDIR`. A base under `/tmp` or `/var/tmp` is left out.
pub fn bases() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        out.push(PathBuf::from(home).join("tmp"));
    }
    for var in ["XDG_RUNTIME_DIR", "TMPDIR"] {
        if let Some(dir) = std::env::var_os(var).filter(|d| !d.is_empty()) {
            out.push(PathBuf::from(dir));
        }
    }
    out.retain(|b| b.is_absolute() && !b.starts_with("/tmp") && !b.starts_with("/var/tmp"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let d = bases()
            .into_iter()
            .next()
            .expect("HOME is set")
            .join(format!("melt-helper-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_base_that_forces_a_path_past_sun_len_is_refused_with_its_length() {
        let deep = PathBuf::from("/").join("d".repeat(120));
        let err = SocketDir::under(std::slice::from_ref(&deep), "flowd.sock").unwrap_err();
        assert!(err.contains(HELPER), "{err}");
        assert!(err.contains("SUN_LEN"), "{err}");
        let tried = deep.join(format!("melt-{}-", std::process::id()));
        assert!(err.contains(&tried.display().to_string()), "{err}");
        let len = err
            .rsplit_once('(')
            .and_then(|(_, rest)| rest.split_once(" bytes)"))
            .map(|(n, _)| n.parse::<usize>().unwrap())
            .expect("the length is named");
        assert!(len > MAX_SUN_PATH, "{err}");
        assert!(!deep.exists());
    }

    #[test]
    fn the_first_base_that_fits_is_used_and_removed_on_drop() {
        let short = scratch();
        let deep = short.join("d".repeat(100));
        let dir = SocketDir::under(&[deep.clone(), short.clone()], "flowd.sock").unwrap();
        assert!(dir.starts_with(&short) && !dir.starts_with(&deep));
        let socket = dir.socket("flowd.sock");
        assert!(socket.as_os_str().len() <= MAX_SUN_PATH);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        drop(listener);
        let path = dir.to_path_buf();
        drop(dir);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&short);
    }

    #[test]
    fn no_base_is_refused_by_name() {
        let err = SocketDir::under(&[], "flowd.sock").unwrap_err();
        assert!(
            err.contains(HELPER) && err.contains("no base directory"),
            "{err}"
        );
    }

    #[test]
    fn root_temp_directories_are_never_a_base() {
        assert!(bases()
            .iter()
            .all(|b| !b.starts_with("/tmp") && !b.starts_with("/var/tmp")));
    }
}
