//! Writing a program a test then runs, without `ETXTBSY`.
//!
//! The race: tests run on many threads of one process, and many of them fork.
//! A file written in this process is open for writing for a moment, and a
//! `fork` on another thread in that moment copies the write descriptor into the
//! child. `O_CLOEXEC` closes it only when the child execs, and until then an
//! `execve` of the file fails with `ETXTBSY` (os error 26). Closing, fsyncing
//! or renaming in this process does not help: the child's copy is of the same
//! open file.
//!
//! So the executable is never opened for writing in this process. The body is
//! written to a sibling `.src` file, which is never executed, so a copied
//! descriptor of it is harmless. `cp` then writes the executable in its own
//! process, after its own exec: no thread of this process can fork a copy of
//! that descriptor. The mode is set by path, which needs no descriptor.
//!
//! The second cause is a shared name. Each test module once kept its own
//! counter for scratch names, so `native_wire_tests` and
//! `native_nest_wire_tests` both made `launcher-<pid>-<n>` in one process. One
//! test rewrote or removed the other's `fastenv-ns` while it ran: `ETXTBSY`, a
//! launcher that printed the wrong features, or `No such file`. [`unique`] is
//! one counter for the whole test process, so no two tests share a scratch
//! name.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A scratch name no other test in this process gets: `<tag>-<pid>-<n>`, from
/// one counter shared by every module.
pub(crate) fn unique(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}

/// Write `body` to `path` as an executable, by a child process, so no fork in
/// this test process can hold it open for writing.
pub(crate) fn write_executable(path: &Path, body: &str) {
    let mut src = path.as_os_str().to_owned();
    src.push(".src");
    let src = std::path::PathBuf::from(src);
    std::fs::write(&src, body).unwrap();
    let copied = std::process::Command::new("cp")
        .arg(&src)
        .arg(path)
        .output()
        .expect("cp must be runnable");
    assert!(
        copied.status.success(),
        "cp {} {} failed ({}): {}",
        src.display(),
        path.display(),
        copied.status,
        String::from_utf8_lossy(&copied.stderr).trim()
    );
    std::fs::remove_file(&src).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
