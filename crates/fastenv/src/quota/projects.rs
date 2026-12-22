//! A hard disk bound for volumes, from project quotas the operator set once.
//!
// Plan: fastenv-ci-parity-with-docker (forge plan §5 FastEnv; gap `ci-disk-not-bounded`)
// Intent: a live server can state a hard disk bound, which ctl's native CI requires before it starts a job.
// Approach: `docs/prd.md` section 0.3, item 2, "Static Project Quotas". The operator mounts the volume filesystem with
//           `prjquota` and gives a range of project ids the same hard limits, once, as root. The server assigns one
//           free id to each new volume's empty directory (`FS_IOC_FSSETXATTR`, no privilege) and proves the limit by
//           running into it. A job cannot leave its project: the kernel lets only the initial user namespace change a
//           project id, and a rename or hard link into another project fails with `EXDEV`.
// Status: implemented, compile only, untested. Off unless the operator file has `ci.hard_disk`. No limit was run into.
//!
//! The proof is a write that must fail. `statvfs` shows a project's limit, but it shows a soft limit the same way, and
//! a soft limit can be passed. So the first use of an id allocates one byte range past the limit and then makes files
//! past the inode limit, in an empty directory of that project, and counts the id only when the kernel refuses both.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use linux_raw_sys::general::FS_XFLAG_PROJINHERIT;
use serde::Deserialize;

use super::QuotaMode;

/// The most inodes one class may allow. The proof makes one file more than this.
pub const MAX_CLASS_INODES: u64 = 1_000_000;
/// How far past the byte limit the proof allocates, and the free space it needs beyond the limit.
const PAST: u64 = 1 << 20;

/// Project ids that all carry the same limits, as the operator set them with `setquota -P`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectClass {
    /// The first id of the range. Ids 0 and 1 are never used: 0 is "no project".
    pub first_project_id: u32,
    /// How many ids follow, the first included.
    pub projects: u32,
    /// The hard byte limit of each id.
    pub bytes: u64,
    /// The hard inode limit of each id.
    pub inodes: u64,
}

impl ProjectClass {
    fn ids(&self) -> std::ops::Range<u32> {
        self.first_project_id..self.first_project_id.saturating_add(self.projects)
    }
}

/// Structural checks that need no host.
pub fn check_classes(classes: &[ProjectClass]) -> Result<(), String> {
    if classes.is_empty() {
        return Err("names no project class".to_owned());
    }
    for (i, c) in classes.iter().enumerate() {
        if c.first_project_id < 2 || c.projects == 0 {
            return Err("a class needs at least one id, and ids start at 2".to_owned());
        }
        if c.first_project_id.checked_add(c.projects).is_none() {
            return Err("a class passes the last project id".to_owned());
        }
        if c.bytes == 0 || c.inodes == 0 || c.inodes > MAX_CLASS_INODES {
            return Err(format!(
                "a class needs bytes above zero and inodes from 1 to {MAX_CLASS_INODES}"
            ));
        }
        let (a, b) = (c.ids(), &classes[..i]);
        if b.iter()
            .any(|o| o.ids().start < a.end && a.start < o.ids().end)
        {
            return Err("two classes share a project id".to_owned());
        }
    }
    Ok(())
}

/// The operator's project ids on the filesystem that holds one volume registry.
#[derive(Debug)]
pub struct ProjectPool {
    classes: Vec<ProjectClass>,
    /// The volume registry's data directory.
    data: PathBuf,
    /// The ids whose limits this server ran into.
    proven: Mutex<BTreeSet<u32>>,
    /// One assignment at a time, so two volumes never take one free id.
    assigning: Mutex<()>,
}

impl ProjectPool {
    /// Open the pool over `data`. One id of each class that no volume holds is proven, and a failure refuses the
    /// open: a server that was asked for a hard bound never opens without one. The ids volumes already hold are
    /// proven too. One that is not, such as the id of a full volume, only keeps jobs from writing that volume.
    ///
    /// Call it before any job runs: a proof fills its project for a moment.
    pub fn open(data: &Path, classes: Vec<ProjectClass>) -> Result<ProjectPool, String> {
        check_classes(&classes)?;
        if !super::has_prjquota(data) {
            return Err(format!(
                "{} is not on a filesystem mounted with prjquota",
                data.display()
            ));
        }
        let pool = ProjectPool {
            classes,
            data: data.to_path_buf(),
            proven: Mutex::new(BTreeSet::new()),
            assigning: Mutex::new(()),
        };
        pool.sweep_probes()?;
        let held = pool.held().map_err(|e| format!("volumes: {e}"))?;
        for class in &pool.classes {
            if let Some(free) = class.ids().find(|id| !held.contains(id)) {
                pool.prove(free)?;
            }
        }
        for id in held.into_iter().filter(|id| pool.class_of(*id).is_some()) {
            if let Err(why) = pool.prove(id) {
                tracing::warn!(project = id, %why, "a volume stays unwritable until its limit is proven");
            }
        }
        Ok(pool)
    }

    fn class_of(&self, id: u32) -> Option<&ProjectClass> {
        self.classes.iter().find(|c| c.ids().contains(&id))
    }

    fn proven(&self) -> std::sync::MutexGuard<'_, BTreeSet<u32>> {
        self.proven.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The project ids the volumes hold now.
    fn held(&self) -> io::Result<BTreeSet<u32>> {
        let mut held = BTreeSet::new();
        for entry in fs::read_dir(&self.data)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            match project_of(&entry.path()) {
                Ok((id, _)) => held.insert(id),
                // A volume deleted meanwhile holds none.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
        }
        Ok(held)
    }

    /// Give the empty directory `dir` a free project whose limits fit both budgets, the largest such class first. A
    /// volume that fits none, or finds none free, stays without a project. It can still be read, and a job that
    /// would write it is refused ([`ProjectPool::bound_of`]).
    pub fn assign(&self, dir: &Path, byte_budget: u64, inode_budget: u64) -> Result<(), String> {
        let _one = self.assigning.lock().unwrap_or_else(|p| p.into_inner());
        // A file that is already there would stay outside the project.
        let mut files = fs::read_dir(dir).map_err(|e| format!("the data directory: {e}"))?;
        if files.next().is_some() {
            return Err("the volume already holds files".to_owned());
        }
        let held = self.held().map_err(|e| format!("volumes: {e}"))?;
        let mut fit: Vec<&ProjectClass> = self
            .classes
            .iter()
            .filter(|c| c.bytes <= byte_budget && c.inodes <= inode_budget)
            .collect();
        fit.sort_by_key(|c| std::cmp::Reverse(c.bytes));
        let Some(id) = fit
            .iter()
            .flat_map(|c| c.ids())
            .find(|id| !held.contains(id))
        else {
            return Err("no free project id has limits inside the volume's budgets".to_owned());
        };
        if !self.proven().contains(&id) {
            self.prove(id)?;
        }
        join_project(dir, id)
    }

    /// The hard byte limit that holds for everything written under `dir`, or why none does.
    pub fn bound_of(&self, dir: &Path) -> Result<u64, String> {
        let (id, inherits) = project_of(dir).map_err(|e| format!("its project: {e}"))?;
        let class = self
            .class_of(id)
            .ok_or("it is in no project of the operator's hard disk classes")?;
        if !inherits {
            return Err(format!("its files do not inherit project {id}"));
        }
        if !self.proven().contains(&id) {
            return Err(format!("the limit of project {id} is not proven"));
        }
        Ok(class.bytes)
    }

    fn probe_dir(&self, id: u32) -> PathBuf {
        self.data.join(format!(".hard-disk-probe-{id}"))
    }

    /// Remove what a proof that died left behind.
    fn sweep_probes(&self) -> Result<(), String> {
        for id in self.classes.iter().flat_map(ProjectClass::ids) {
            match fs::remove_dir_all(self.probe_dir(id)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("an old probe of project {id} stays: {e}")),
            }
        }
        Ok(())
    }

    /// Run into both limits of `id`.
    fn prove(&self, id: u32) -> Result<(), String> {
        let class = self
            .class_of(id)
            .ok_or_else(|| format!("project {id} is in no class"))?;
        let dir = self.probe_dir(id);
        let result = (|| {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| format!("no probe directory: {e}"))?;
            join_project(&dir, id)?;
            let shown = space(&dir).map_err(|e| format!("its limits cannot be read: {e}"))?;
            if shown.bytes == 0 || shown.bytes > class.bytes {
                return Err(format!(
                    "the filesystem shows {} bytes, over the {} the class states",
                    shown.bytes, class.bytes
                ));
            }
            if shown.inodes == 0 || shown.inodes > class.inodes {
                return Err(format!(
                    "the filesystem shows {} inodes, over the {} the class states",
                    shown.inodes, class.inodes
                ));
            }
            self.run_into_bytes(&dir, class.bytes)?;
            self.run_into_inodes(&dir, class.inodes)
        })();
        let removed = fs::remove_dir_all(&dir);
        result.map_err(|why| format!("project {id} has no proven hard limit: {why}"))?;
        removed.map_err(|e| format!("the probe of project {id} was not removed: {e}"))?;
        self.proven().insert(id);
        Ok(())
    }

    /// The whole filesystem has room for `bytes` and more, so a refusal is the project's own limit.
    fn room(&self, bytes: u64) -> Result<(), String> {
        let whole = space(&self.data).map_err(|e| e.to_string())?;
        if whole.free <= bytes.saturating_add(PAST) || whole.free_inodes == 0 {
            return Err(
                "the filesystem is too full to show whose limit refuses a write".to_owned(),
            );
        }
        Ok(())
    }

    fn refused_by_project(&self, e: &io::Error, room: u64) -> Result<(), String> {
        match e.raw_os_error() {
            Some(libc::EDQUOT) => Ok(()),
            // XFS answers a full project with ENOSPC. The filesystem itself must still have room.
            Some(libc::ENOSPC) => self.room(room),
            _ => Err(format!(
                "the write past the limit failed for another reason: {e}"
            )),
        }
    }

    fn run_into_bytes(&self, dir: &Path, limit: u64) -> Result<(), String> {
        self.room(limit)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join("bytes"))
            .map_err(|e| format!("no probe file: {e}"))?;
        let len = i64::try_from(limit.saturating_add(PAST))
            .map_err(|_| "the byte limit is too large to run into".to_owned())?;
        let refused = loop {
            // SAFETY: the descriptor is open for the call, and fallocate takes no pointer.
            if unsafe { libc::fallocate64(file.as_raw_fd(), 0, 0, len) } == 0 {
                return Err("a write past the byte limit was accepted".to_owned());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                break e;
            }
        };
        drop(file);
        // The range that was allocated is given back before the room is read again.
        fs::remove_file(dir.join("bytes")).map_err(|e| format!("the probe file stays: {e}"))?;
        self.refused_by_project(&refused, 0)
    }

    fn run_into_inodes(&self, dir: &Path, limit: u64) -> Result<(), String> {
        for n in 0..=limit {
            if let Err(e) = File::create(dir.join(n.to_string())) {
                return self.refused_by_project(&e, 0);
            }
        }
        Err("a file past the inode limit was accepted".to_owned())
    }
}

/// Put the empty directory `dir` in project `id`, and read it back.
fn join_project(dir: &Path, id: u32) -> Result<(), String> {
    match super::assign_project_quota(dir, id, 0) {
        Ok(QuotaMode::Hard) => {}
        Ok(QuotaMode::Soft) => return Err(format!("the filesystem did not take project {id}")),
        Err(e) => return Err(format!("project {id}: {e:#}")),
    }
    match project_of(dir) {
        Ok((got, true)) if got == id => Ok(()),
        Ok((got, _)) => Err(format!("the directory is in project {got}, not {id}")),
        Err(e) => Err(format!("project {id} cannot be read back: {e}")),
    }
}

/// A directory's project id, and whether what is made in it joins that project.
fn project_of(dir: &Path) -> io::Result<(u32, bool)> {
    let fd = OwnedFd::from(File::open(dir)?);
    let x = super::fsgetxattr(&fd).map_err(io::Error::from)?;
    Ok((x.fsx_projid, x.fsx_xflags & FS_XFLAG_PROJINHERIT != 0))
}

struct Space {
    bytes: u64,
    free: u64,
    inodes: u64,
    free_inodes: u64,
}

/// What `statvfs` shows at `dir`. In a project with a limit these are the project's own numbers.
fn space(dir: &Path) -> io::Result<Space> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: an all-zero statvfs64 is a valid value, `path` is NUL-terminated and `s` outlives the call.
    let s = unsafe {
        let mut s: libc::statvfs64 = std::mem::zeroed();
        if libc::statvfs64(path.as_ptr(), &mut s) != 0 {
            return Err(io::Error::last_os_error());
        }
        s
    };
    let unit = s.f_frsize;
    Ok(Space {
        bytes: s.f_blocks.saturating_mul(unit),
        free: s.f_bavail.saturating_mul(unit),
        inodes: s.f_files,
        free_inodes: s.f_favail,
    })
}
