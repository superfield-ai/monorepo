//! Mount points a pinned image tree does not hold.
//!
// Plan: fastenv-ci-parity-with-docker (forge plan §5 FastEnv; gap `ci-mount-point-not-in-image`)
// Intent: a CI job mounts its source, store and build folder in any image, as Docker lets it.
// Approach: the pinned tree is the read-only lower layer of an overlay whose upper layer is a fresh folder of this one
//           launch. fastenv-ns makes the missing directory in the upper layer, then remounts the whole root read-only,
//           as it always has. The installed launcher already does this for an overlay, so none is reinstalled.
// Status: implemented, compile only, untested. Off unless the operator file says `ci.make_mount_points`. A job that
//         misses no mount point starts exactly as before.
//!
//! The verified tree is never written: overlayfs opens a lower layer read-only. The job gains no writable place: the
//! root it sees is read-only before its first instruction, and its folder on the host is outside every bind.

use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use super::barrier::JobMounts;
use crate::ns::{self, Overlay};

/// What fastenv-ns itself mounts onto in every job.
const LAUNCHER_POINTS: [&str; 3] = ["/proc", "/dev", "/tmp"];

/// Whether `target` is in the tree at `root`, as a plain file or a plain directory under plain directories. A
/// symlink, or a file where a directory belongs, is refused and never replaced.
pub fn present(root: &Path, target: &Path, file: bool) -> Result<bool, String> {
    let mut at = root.to_path_buf();
    let mut parts = target.components().peekable();
    while let Some(c) = parts.next() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => {
                at.push(n);
                let md = match std::fs::symlink_metadata(&at) {
                    Ok(md) => md,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                    Err(e) => return Err(format!("{} cannot be read: {e}", target.display())),
                };
                let want_file = file && parts.peek().is_none();
                let plain = if want_file { md.is_file() } else { md.is_dir() };
                if !plain {
                    return Err(format!(
                        "{} is in the image and is not a plain {}",
                        target.display(),
                        if want_file { "file" } else { "directory" }
                    ));
                }
            }
            _ => return Err(format!("the path {} is not clean", target.display())),
        }
    }
    Ok(true)
}

/// Whether this launch needs a mount point the image lacks. `files` are the delivered files' paths.
pub fn missing<'a>(
    mounts: &JobMounts,
    files: impl IntoIterator<Item = &'a Path>,
) -> Result<bool, String> {
    let Some(root) = &mounts.root else {
        return Ok(false);
    };
    let mut any = false;
    for p in LAUNCHER_POINTS {
        any |= !present(root, Path::new(p), false)?;
    }
    let binds = mounts.binds.iter().map(|b| b.target.as_path());
    for (target, file) in binds
        .map(|t| (t, false))
        .chain(files.into_iter().map(|f| (f, true)))
    {
        if present(root, target, file)? {
            continue;
        }
        // It would be made inside the other mount, which is a volume's own data and not this launch's.
        if let Some(over) = mounts
            .binds
            .iter()
            .map(|b| &b.target)
            .find(|t| *t != target && target.starts_with(t))
        {
            return Err(format!(
                "{} is not in the image and lies inside the mount at {}",
                target.display(),
                over.display()
            ));
        }
        if LAUNCHER_POINTS.iter().any(|p| target.starts_with(p)) {
            return Err(format!(
                "{} lies inside a folder the launcher mounts",
                target.display()
            ));
        }
        any = true;
    }
    Ok(any)
}

/// Make the folders of one launch under the fresh directory `dir`: the mount target, and the overlay over `lower`.
pub fn overlay(dir: &Path, lower: &Path) -> io::Result<(PathBuf, Overlay)> {
    let made = |name: &str, mode: u32| {
        let p = dir.join(name);
        std::fs::DirBuilder::new().mode(0o700).create(&p)?;
        // The umask never narrows it: the upper folder's mode is the mode of the job's `/`.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))?;
        Ok::<_, io::Error>(p)
    };
    let of_root = std::fs::metadata(lower)?.permissions().mode() & 0o7777;
    let o = Overlay {
        lowers: vec![lower.to_path_buf()],
        upper: made("upper", of_root)?,
        work: made("work", 0o700)?,
    };
    if let Some(bad) = [&o.lowers[0], &o.upper, &o.work]
        .into_iter()
        .find(|p| !ns::overlay_path_ok(p))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} cannot name an overlay layer", bad.display()),
        ));
    }
    Ok((made("root", 0o700)?, o))
}

/// Overlayfs leaves folders of mode zero in its work folder. Open them to their owner, so the launch can be removed.
pub fn unlock(dir: &Path) {
    for name in ["work", "index"] {
        let p = dir.join("work").join(name);
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
    }
}
