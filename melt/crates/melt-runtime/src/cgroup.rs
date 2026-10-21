//! cgroup v2: one cgroup per container under the runtime's cgroup root, with `memory.max`, `pids.max`, and
//! `cpu.max` written before the child runs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::launch::Limits;

pub(crate) const CONTROLLERS: [&str; 3] = ["memory", "pids", "cpu"];
const CPU_PERIOD_US: u64 = 100_000;

/// Check cgroup v2 and the controllers, create `root`, and delegate the controllers to its children.
pub(crate) fn prepare_root(root: &Path) -> Result<()> {
    let mount = Path::new("/sys/fs/cgroup");
    if !mount.join("cgroup.controllers").is_file() {
        return Err(Error::Host(
            "cgroup v2 is not mounted at /sys/fs/cgroup; melt-runtime needs the unified hierarchy"
                .into(),
        ));
    }
    if !root.starts_with(mount) || root == mount {
        return Err(Error::Host(format!(
            "cgroup root {} must be a cgroup below /sys/fs/cgroup",
            root.display()
        )));
    }
    fs::create_dir_all(root).map_err(|e| {
        Error::Host(format!(
            "cannot create cgroup {} ({e}); the launcher must run as root with a writable cgroup2 mount",
            root.display()
        ))
    })?;
    let available = fs::read_to_string(root.join("cgroup.controllers"))?;
    let enabled = fs::read_to_string(root.join("cgroup.subtree_control"))?;
    for c in CONTROLLERS {
        if enabled.split_whitespace().any(|x| x == c) {
            continue;
        }
        if !available.split_whitespace().any(|x| x == c) {
            let parent = root.parent().unwrap_or(mount);
            return Err(Error::Host(format!(
                "the {c} controller is not delegated to {}; add +{c} to {}/cgroup.subtree_control",
                root.display(),
                parent.display()
            )));
        }
        fs::write(root.join("cgroup.subtree_control"), format!("+{c}")).map_err(|e| {
            Error::Host(format!(
                "cannot enable the {c} controller under {} ({e})",
                root.display()
            ))
        })?;
    }
    Ok(())
}

/// Rootless: make `root` below `base`, a cgroup the user owns (`rootless::delegated_base`), and give every cgroup
/// from `base` down to `root` the controllers its children need. Only a cgroup the user owns is written.
pub(crate) fn prepare_root_rootless(root: &Path, base: &Path) -> Result<()> {
    if !root.starts_with(base) || root == base {
        return Err(Error::Host(format!(
            "cgroup root {} must be a cgroup below {}, the cgroup delegated to this user",
            root.display(),
            base.display()
        )));
    }
    let denied = |what: &str, p: &Path, e: io::Error| {
        Error::Host(format!(
            "cgroup delegation: cannot {what} {} ({e}); the cgroup subtree below {} must be delegated to this user",
            p.display(),
            base.display()
        ))
    };
    fs::create_dir_all(root).map_err(|e| denied("create", root, e))?;
    let mut chain: Vec<&Path> = root.ancestors().take_while(|a| *a != base).collect();
    chain.push(base);
    // From the delegated base down to the root itself: each level passes the controllers to its children.
    for dir in chain.into_iter().rev() {
        let enabled = fs::read_to_string(dir.join("cgroup.subtree_control"))?;
        for c in CONTROLLERS {
            if enabled.split_whitespace().any(|x| x == c) {
                continue;
            }
            fs::write(dir.join("cgroup.subtree_control"), format!("+{c}")).map_err(|e| {
                Error::Host(format!(
                    "cgroup delegation: cannot enable the {c} controller under {} ({e}); the {c} controller must be delegated to this user and {} must hold no process",
                    dir.display(),
                    dir.display()
                ))
            })?;
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Cgroup {
    path: PathBuf,
}

impl Cgroup {
    pub(crate) fn create(root: &Path, id: &str, limits: &Limits) -> Result<Cgroup> {
        let path = root.join(id);
        fs::create_dir(&path)?;
        let cg = Cgroup { path };
        let set = |file: &str, value: String| -> Result<()> {
            fs::write(cg.path.join(file), &value).map_err(|e| {
                Error::Host(format!(
                    "cannot write {value:?} to {} ({e})",
                    cg.path.join(file).display()
                ))
            })
        };
        let outcome = (|| {
            if let Some(m) = limits.memory_bytes {
                set("memory.max", m.to_string())?;
                // Without this, a memory limit only moves pages to swap.
                if cg.path.join("memory.swap.max").exists() {
                    set("memory.swap.max", "0".into())?;
                }
            }
            if let Some(p) = limits.pids {
                set("pids.max", p.to_string())?;
            }
            if let Some(ms) = limits.cpu_millis {
                set(
                    "cpu.max",
                    format!("{} {CPU_PERIOD_US}", ms * CPU_PERIOD_US / 1000),
                )?;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => Ok(cg),
            Err(e) => {
                let _ = fs::remove_dir(&cg.path);
                Err(e)
            }
        }
    }

    /// A cgroup this runtime made earlier, found again after a restart.
    pub(crate) fn existing(path: PathBuf) -> Cgroup {
        Cgroup { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn add(&self, pid: i32) -> io::Result<()> {
        fs::write(self.path.join("cgroup.procs"), pid.to_string())
    }

    /// Kill every process in the cgroup. Returns false when the kernel has no `cgroup.kill` (before 5.14).
    pub(crate) fn kill(&self) -> bool {
        let f = self.path.join("cgroup.kill");
        f.exists() && fs::write(f, "1").is_ok()
    }

    /// Wait until the kernel reports the cgroup empty (`populated 0` in `cgroup.events`), for at most `limit`. The
    /// file raises `POLLPRI` on each change, so this waits on the event and does not poll on a timer. A busy host can
    /// take longer than any fixed pause to tear a large process tree down, and `rmdir` fails until it has.
    pub(crate) fn wait_empty(&self, limit: Duration) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let file = match fs::File::open(self.path.join("cgroup.events")) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        wait_empty_on(
            || {
                let mut buf = [0u8; 256];
                let n = match file.read_at(&mut buf, 0) {
                    Ok(n) => n,
                    // The cgroup was removed under us.
                    Err(e) if e.raw_os_error() == Some(libc::ENODEV) => return Ok(true),
                    Err(e) => return Err(e),
                };
                Ok(String::from_utf8_lossy(&buf[..n]).contains("populated 0"))
            },
            |left| crate::sys::poll_pri(&file, left),
            limit,
        )
    }

    /// Remove the cgroup, waiting for the kernel to finish emptying it.
    pub(crate) fn remove(&self) -> io::Result<()> {
        self.wait_empty(Duration::from_secs(60))?;
        let mut last = None;
        for _ in 0..250 {
            match fs::remove_dir(&self.path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => last = Some(e),
            }
            sleep(Duration::from_millis(20));
        }
        Err(last.unwrap_or_else(|| io::Error::other("cgroup did not empty")))
    }
}

fn wait_empty_on<R, P>(mut read: R, mut poll: P, limit: Duration) -> io::Result<()>
where
    R: FnMut() -> io::Result<bool>,
    P: FnMut(Duration) -> io::Result<bool>,
{
    let deadline = std::time::Instant::now() + limit;
    loop {
        if read()? {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || !poll(left)? {
            return Err(io::Error::other(format!(
                "cgroup still has processes after {limit:?}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::wait_empty_on;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn drop_waits_for_the_populated_zero_event() {
        let state = Arc::new(Mutex::new(false));
        let read_state = Arc::clone(&state);
        let poll_state = Arc::clone(&state);
        let poll_count = Arc::new(Mutex::new(0));
        let count_state = Arc::clone(&poll_count);
        wait_empty_on(
            move || Ok(*read_state.lock().unwrap()),
            move |_| {
                *count_state.lock().unwrap() += 1;
                *poll_state.lock().unwrap() = true;
                Ok(true)
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(
            *poll_count.lock().unwrap(),
            1,
            "the wait must be event-driven"
        );
    }
}
