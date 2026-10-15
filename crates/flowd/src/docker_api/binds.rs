//! Leaf per bind (`docs/technical/ci-docker-proxy.md`, "Leaf per bind").
//!
//! A bind source the job asks for lives under its `TMPDIR`, which the job
//! can rewrite at will. dockerd and runc walk the source path on the host at
//! start, so any component the job controls can be swapped for a symlink
//! between the proxy's check and the start (the phase 2a control proves
//! it). So before the create, flowd moves the directory into a fresh
//! `binds/<m>/` whose every ancestor flowd owns at `0755`, and binds that.
//!
//! - Every path is opened with `openat2(RESOLVE_BENEATH |
//!   RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`; the parent is held as an
//!   fd, so a renamed or replaced parent path cannot redirect the move.
//! - Both moves use `renameat2(RENAME_NOREPLACE)`. Nothing is overwritten.
//! - After the move, `st_dev`/`st_ino` must match what was checked; on a
//!   mismatch whatever arrived goes back and the bind is refused.
//! - Different filesystems are refused (`EXDEV`). There is no copy.
//! - Each move is written to `binds.ledger` and `fsync`ed first.
//! - The moved tree gets POSIX ACL entries for the child uid (65534) and the
//!   job uid, so a 65534 child can write it and the job can still read and
//!   remove what the child wrote.
//! - Reconcile restores ledgered directories, or reports them. It never
//!   deletes anything under `binds/`.

use super::{Refusal, CHILD_UID};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

fn refusal(rule: &'static str, what: String, why: impl Into<String>) -> Refusal {
    Refusal {
        rule,
        what,
        why: why.into(),
    }
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).expect("no NUL in a path")
}

/// Open `path` (absolute) with no symlink anywhere in it.
fn open_dir_abs(path: &Path) -> std::io::Result<OwnedFd> {
    let root = open_flags(
        libc::AT_FDCWD,
        Path::new("/"),
        libc::O_PATH | libc::O_DIRECTORY,
        0,
    )?;
    let rel = path.strip_prefix("/").unwrap_or(path);
    if rel.as_os_str().is_empty() {
        return Ok(root);
    }
    open_beneath(&root, rel, libc::O_PATH | libc::O_DIRECTORY)
}

fn open_flags(dirfd: i32, path: &Path, flags: i32, resolve: u64) -> std::io::Result<OwnedFd> {
    let c = cstr(path);
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve,
    };
    // SAFETY: arguments match openat2(2); result checked.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dirfd,
            c.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: a fresh fd we own.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }
}

/// `openat2(dir, rel, flags, BENEATH | NO_SYMLINKS | NO_MAGICLINKS)`.
fn open_beneath(dir: &OwnedFd, rel: &Path, flags: i32) -> std::io::Result<OwnedFd> {
    open_flags(
        dir.as_raw_fd(),
        rel,
        flags,
        RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
    )
}

fn fstat(fd: &OwnedFd) -> std::io::Result<libc::stat> {
    // SAFETY: zeroed stat is a valid out-buffer; result checked.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(st)
    }
}

/// `renameat2(..., RENAME_NOREPLACE)`.
fn rename_noreplace(
    from_dir: &OwnedFd,
    from: &Path,
    to_dir: &OwnedFd,
    to: &Path,
) -> std::io::Result<()> {
    let (a, b) = (cstr(from), cstr(to));
    // SAFETY: valid fds and C strings; result checked.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir.as_raw_fd(),
            a.as_ptr(),
            to_dir.as_raw_fd(),
            b.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The startup check: every directory from `path` up to `/` is owned by
/// `owner` or root and writable by nobody else. Refused by name, naming the
/// first bad directory. Production has no way to stop the walk early.
pub fn check_ancestry(path: &Path, owner: u32) -> Result<(), String> {
    walk_ancestry(path, Path::new("/"), owner)
}

/// flowd startup: make `docker_api.binds_root` if it is missing (the leaf
/// only, at 0755; its parent must already exist), then refuse by name
/// unless every directory up to `/` is clean. Never made by hand.
pub fn prepare_binds_root(root: &Path) -> Result<(), String> {
    prepare_binds_root_until(root, Path::new("/"))
}

fn prepare_binds_root_until(root: &Path, stop: &Path) -> Result<(), String> {
    if !root.is_absolute() {
        return Err(format!(
            "flowd refuses to start: docker_api.binds_root {} is not an absolute path",
            root.display()
        ));
    }
    if !root.exists() {
        std::fs::create_dir(root).map_err(|e| {
            format!(
                "flowd refuses to start: cannot create docker_api.binds_root {}: {e}",
                root.display()
            )
        })?;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("flowd refuses to start: {}: {e}", root.display()))?;
    }
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };
    walk_ancestry(root, stop, me).map_err(|e| {
        format!(
            "flowd refuses to start: docker_api.binds_root {}: {e}",
            root.display()
        )
    })
}

/// [`prepare_binds_root`] with the ancestry walk stopping at `stop`. Tests
/// only.
#[cfg(test)]
pub(crate) fn prepare_binds_root_for_test(root: &Path, stop: &Path) -> Result<(), String> {
    prepare_binds_root_until(root, stop)
}

/// [`check_ancestry`] stopping at `stop`: tests only, because this host's
/// scratch ancestors are `0775`.
#[cfg(test)]
pub(crate) fn check_ancestry_until(path: &Path, stop: &Path, owner: u32) -> Result<(), String> {
    walk_ancestry(path, stop, owner)
}

fn walk_ancestry(path: &Path, stop: &Path, owner: u32) -> Result<(), String> {
    let mut p = path.to_path_buf();
    loop {
        let md = std::fs::symlink_metadata(&p).map_err(|e| {
            format!(
                "docker proxy refuses to start: cannot stat {}: {e}",
                p.display()
            )
        })?;
        let mode = md.permissions().mode() & 0o7777;
        let bad_owner = md.uid() != owner && md.uid() != 0;
        if !md.is_dir() || mode & 0o022 != 0 || bad_owner {
            return Err(format!(
                "docker proxy refuses to start: {} is mode {:o}, owned by {}; every directory \
                 above binds/ must be 0755 or stricter and owned by flowd or root",
                p.display(),
                mode,
                md.uid()
            ));
        }
        if p == stop || !p.pop() {
            return Ok(());
        }
    }
}

/// One bound directory.
#[derive(Debug)]
struct Bound {
    m: u64,
    name: String,
    parent: OwnedFd,
    users: usize,
}

/// A test hook run between the check and the move.
pub type MoveHook = Box<dyn FnMut(&Path) + Send>;

/// The binds of one run.
pub struct Binder {
    run_dir: PathBuf,
    binds: OwnedFd,
    binds_dev: u64,
    tmpdir_root: PathBuf,
    root_fd: OwnedFd,
    job_uid: u32,
    ledger: File,
    seq: u64,
    next_m: u64,
    active: BTreeMap<PathBuf, Bound>,
    /// Runs between the check and the move. Tests use it to swap a path at
    /// the worst moment. Absent from production builds.
    #[cfg(test)]
    pub(crate) before_move: Option<MoveHook>,
    /// The defeat seam for the held-parent guard: re-open the parent by
    /// path after the check instead of using the held fd. Absent from
    /// production builds.
    #[cfg(test)]
    pub(crate) reopen_parent_by_path: bool,
}

impl Binder {
    /// Open the run's binder. `run_dir` is `<run_root>/<run-id>`. The
    /// ancestry check always walks up to `/`.
    pub fn open(run_dir: &Path, tmpdir_root: &Path, job_uid: u32) -> Result<Binder, String> {
        Self::open_inner(run_dir, tmpdir_root, job_uid, Path::new("/"))
    }

    /// [`Binder::open`] with the ancestry check stopping at `stop`. Tests
    /// only.
    #[cfg(test)]
    pub(crate) fn open_until(
        run_dir: &Path,
        tmpdir_root: &Path,
        job_uid: u32,
        stop: &Path,
    ) -> Result<Binder, String> {
        Self::open_inner(run_dir, tmpdir_root, job_uid, stop)
    }

    fn open_inner(
        run_dir: &Path,
        tmpdir_root: &Path,
        job_uid: u32,
        stop: &Path,
    ) -> Result<Binder, String> {
        let binds_path = run_dir.join("binds");
        if !binds_path.is_dir() {
            std::fs::create_dir(&binds_path)
                .map_err(|e| format!("cannot create {}: {e}", binds_path.display()))?;
        }
        std::fs::set_permissions(&binds_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        // SAFETY: geteuid cannot fail.
        let me = unsafe { libc::geteuid() };
        walk_ancestry(&binds_path, stop, me)?;
        let binds = open_dir_abs(&binds_path)
            .map_err(|e| format!("cannot open {}: {e}", binds_path.display()))?;
        let binds_dev = fstat(&binds).map_err(|e| e.to_string())?.st_dev;
        let root_fd = open_dir_abs(tmpdir_root)
            .map_err(|e| format!("cannot open the job TMPDIR {}: {e}", tmpdir_root.display()))?;
        let ledger_path = run_dir.join("binds.ledger");
        let ledger = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ledger_path)
            .map_err(|e| format!("cannot open {}: {e}", ledger_path.display()))?;
        std::fs::set_permissions(&ledger_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        let next_m = std::fs::read_dir(&binds_path)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u64>().ok())
            .max()
            .map_or(0, |m| m + 1);
        Ok(Binder {
            run_dir: run_dir.to_path_buf(),
            binds,
            binds_dev,
            tmpdir_root: tmpdir_root.to_path_buf(),
            root_fd,
            job_uid,
            ledger,
            seq: 0,
            next_m,
            active: BTreeMap::new(),
            #[cfg(test)]
            before_move: None,
            #[cfg(test)]
            reopen_parent_by_path: false,
        })
    }

    fn record(&mut self, mut event: Value) -> Result<(), String> {
        self.seq += 1;
        event["seq"] = json!(self.seq);
        writeln!(self.ledger, "{event}").map_err(|e| e.to_string())?;
        self.ledger.sync_all().map_err(|e| e.to_string())?;
        File::open(&self.run_dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| e.to_string())
    }

    /// The host path of a bound source's leaf.
    pub fn leaf_path(&self, m: u64, name: &str) -> PathBuf {
        self.run_dir.join("binds").join(m.to_string()).join(name)
    }

    /// Move `source` (a host path under the job's `TMPDIR`) into its own
    /// leaf, or reuse the leaf it is already in. Returns the leaf's host
    /// path, the bind source the create gets.
    pub fn bind(&mut self, source: &Path) -> Result<PathBuf, Refusal> {
        if let Some(b) = self.active.get_mut(source) {
            b.users += 1;
            let (m, name) = (b.m, b.name.clone());
            return Ok(self.leaf_path(m, &name));
        }
        let what = || format!("bind of '{}'", source.display());
        if let Some(other) = self
            .active
            .keys()
            .find(|a| source.starts_with(a) || a.starts_with(source))
        {
            return Err(refusal(
                "nested-bind",
                what(),
                format!(
                    "it nests with '{}', which is already bound",
                    other.display()
                ),
            ));
        }
        let rel = source
            .strip_prefix(&self.tmpdir_root)
            .ok()
            .filter(|r| !r.as_os_str().is_empty())
            .ok_or_else(|| refusal("foreign-bind", what(), "it is not under the job's TMPDIR"))?;
        let name = rel
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| refusal("foreign-bind", what(), "it has no usable name"))?
            .to_string();
        let parent_rel = rel.parent().unwrap_or(Path::new(""));
        let parent = if parent_rel.as_os_str().is_empty() {
            open_flags(
                self.root_fd.as_raw_fd(),
                Path::new("."),
                libc::O_PATH | libc::O_DIRECTORY,
                0,
            )
        } else {
            open_beneath(&self.root_fd, parent_rel, libc::O_PATH | libc::O_DIRECTORY)
        }
        .map_err(|e| {
            refusal(
                "bind-symlink",
                what(),
                format!("its parent does not resolve without symlinks: {e}"),
            )
        })?;
        let checked = open_beneath(&parent, Path::new(&name), libc::O_PATH | libc::O_DIRECTORY)
            .map_err(|e| {
                refusal(
                    "bind-symlink",
                    what(),
                    format!("it is not a plain directory: {e}"),
                )
            })?;
        let st = fstat(&checked).map_err(|e| refusal("bind-symlink", what(), e.to_string()))?;
        let parent_st =
            fstat(&parent).map_err(|e| refusal("bind-symlink", what(), e.to_string()))?;
        if st.st_dev != self.binds_dev {
            return Err(refusal(
                "bind-cross-device",
                what(),
                format!(
                    "it is on a different filesystem from {}; a bind is moved, never copied",
                    self.run_dir.display()
                ),
            ));
        }
        let m = self.next_m;
        self.next_m += 1;
        let m_path = self.run_dir.join("binds").join(m.to_string());
        std::fs::create_dir(&m_path)
            .and_then(|_| std::fs::set_permissions(&m_path, std::fs::Permissions::from_mode(0o755)))
            .map_err(|e| refusal("bind-io", what(), e.to_string()))?;
        let m_fd = open_beneath(
            &self.binds,
            Path::new(&m.to_string()),
            libc::O_PATH | libc::O_DIRECTORY,
        )
        .map_err(|e| refusal("bind-io", what(), e.to_string()))?;
        self.record(json!({
            "event": "move-in", "m": m, "name": name, "from": source,
            "parent_dev": parent_st.st_dev, "parent_ino": parent_st.st_ino,
            "dev": st.st_dev, "ino": st.st_ino,
        }))
        .map_err(|e| refusal("bind-io", what(), e))?;
        #[cfg(test)]
        if let Some(hook) = self.before_move.as_mut() {
            hook(source);
        }
        #[cfg(test)]
        let parent = if self.reopen_parent_by_path {
            // The defeat seam: what a path-based implementation would do.
            let c = cstr(source.parent().expect("a source has a parent"));
            // SAFETY: a valid C string; result checked.
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            assert!(fd >= 0, "seam: reopen parent by path");
            // SAFETY: a fresh fd we own.
            unsafe { OwnedFd::from_raw_fd(fd) }
        } else {
            parent
        };
        match rename_noreplace(&parent, Path::new(&name), &m_fd, Path::new(&name)) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                let _ = self.record(json!({"event": "not-moved", "m": m, "why": "EXDEV"}));
                return Err(refusal(
                    "bind-cross-device",
                    what(),
                    "it is on a different filesystem; a bind is moved, never copied",
                ));
            }
            Err(e) => {
                let _ = self.record(json!({"event": "not-moved", "m": m, "why": e.to_string()}));
                return Err(refusal("bind-io", what(), format!("cannot move it: {e}")));
            }
        }
        // Verify: the thing that arrived is the thing that was checked.
        let arrived = open_beneath(&m_fd, Path::new(&name), libc::O_PATH).and_then(|fd| fstat(&fd));
        let same = arrived.as_ref().is_ok_and(|a| {
            a.st_dev == st.st_dev
                && a.st_ino == st.st_ino
                && a.st_mode & libc::S_IFMT == libc::S_IFDIR
        });
        if !same {
            let back = rename_noreplace(&m_fd, Path::new(&name), &parent, Path::new(&name));
            let _ = self.record(json!({
                "event": if back.is_ok() { "returned" } else { "return-blocked" },
                "m": m, "why": "swapped between check and move",
            }));
            return Err(refusal(
                "bind-swapped",
                what(),
                "the directory changed between check and move",
            ));
        }
        self.record(json!({"event": "moved-in", "m": m}))
            .map_err(|e| refusal("bind-io", what(), e))?;
        let leaf = open_beneath(&m_fd, Path::new(&name), libc::O_RDONLY | libc::O_DIRECTORY)
            .map_err(|e| refusal("bind-io", what(), e.to_string()))?;
        grant_tree(&leaf, self.job_uid).map_err(|e| refusal("bind-acl", what(), e))?;
        self.active.insert(
            source.to_path_buf(),
            Bound {
                m,
                name: name.clone(),
                parent,
                users: 1,
            },
        );
        Ok(self.leaf_path(m, &name))
    }

    /// One user of `source` is gone. The last one moves it back. A blocked
    /// return leaves the directory in `binds/` and is an error naming it.
    pub fn release(&mut self, source: &Path) -> Result<(), String> {
        let Some(b) = self.active.get_mut(source) else {
            return Ok(());
        };
        b.users -= 1;
        if b.users > 0 {
            return Ok(());
        }
        let b = self.active.remove(source).expect("present");
        let m_fd = open_beneath(
            &self.binds,
            Path::new(&b.m.to_string()),
            libc::O_PATH | libc::O_DIRECTORY,
        )
        .map_err(|e| e.to_string())?;
        self.record(json!({"event": "move-back", "m": b.m}))?;
        match rename_noreplace(&m_fd, Path::new(&b.name), &b.parent, Path::new(&b.name)) {
            Ok(()) => {
                self.record(json!({"event": "returned", "m": b.m}))?;
                let _ = std::fs::remove_dir(self.run_dir.join("binds").join(b.m.to_string()));
                Ok(())
            }
            Err(e) => {
                let kept = self.leaf_path(b.m, &b.name);
                let _ =
                    self.record(json!({"event": "return-blocked", "m": b.m, "why": e.to_string()}));
                Err(format!(
                    "docker proxy could not return {}: {}; the directory is kept at {}",
                    source.display(),
                    if e.raw_os_error() == Some(libc::EEXIST) {
                        "something now occupies it".to_string()
                    } else {
                        e.to_string()
                    },
                    kept.display()
                ))
            }
        }
    }
}

/// What reconcile did with one ledgered directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    Restored { from: PathBuf },
    Kept { leaf: PathBuf, why: String },
}

/// Restore every directory a run's ledger says is still in `binds/`, or
/// report it. Never deletes.
pub fn reconcile(run_dir: &Path) -> Vec<Reconciled> {
    let mut state: BTreeMap<u64, Value> = BTreeMap::new();
    if let Ok(f) = File::open(run_dir.join("binds.ledger")) {
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(m) = v["m"].as_u64() else { continue };
            match v["event"].as_str() {
                Some("move-in") => {
                    state.insert(m, v);
                }
                Some("returned") | Some("not-moved") => {
                    state.remove(&m);
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for (m, rec) in state {
        let name = rec["name"].as_str().unwrap_or_default().to_string();
        let from = PathBuf::from(rec["from"].as_str().unwrap_or_default());
        let leaf = run_dir.join("binds").join(m.to_string()).join(&name);
        if std::fs::symlink_metadata(&leaf).is_err() {
            continue;
        }
        let kept = |why: String| Reconciled::Kept {
            leaf: leaf.clone(),
            why,
        };
        let parent = match from.parent().map(open_dir_abs) {
            Some(Ok(p)) => p,
            Some(Err(e)) => {
                out.push(kept(format!(
                    "its old parent does not open without symlinks: {e}"
                )));
                continue;
            }
            None => {
                out.push(kept("the ledger names no parent".into()));
                continue;
            }
        };
        let same_parent = fstat(&parent).is_ok_and(|s| {
            Some(s.st_dev) == rec["parent_dev"].as_u64()
                && Some(s.st_ino) == rec["parent_ino"].as_u64()
        });
        if !same_parent {
            out.push(kept(
                "its old parent is not the directory the ledger names".into(),
            ));
            continue;
        }
        let m_dir = run_dir.join("binds").join(m.to_string());
        let m_fd = match open_dir_abs(&m_dir) {
            Ok(fd) => fd,
            Err(e) => {
                out.push(kept(e.to_string()));
                continue;
            }
        };
        match rename_noreplace(&m_fd, Path::new(&name), &parent, Path::new(&name)) {
            Ok(()) => {
                let _ = std::fs::remove_dir(&m_dir);
                out.push(Reconciled::Restored { from });
            }
            Err(e) => out.push(kept(format!("cannot move it back: {e}"))),
        }
    }
    out
}

/// Point a checked create body's bind sources at their leaves.
pub fn rewrite_bind_sources(body: &mut Value, leaves: &BTreeMap<PathBuf, PathBuf>) {
    let host = &mut body["HostConfig"];
    if let Some(binds) = host.get_mut("Binds").and_then(Value::as_array_mut) {
        for b in binds.iter_mut() {
            let Some(spec) = b.as_str() else { continue };
            let (src, rest) = spec.split_once(':').unwrap_or((spec, ""));
            if let Some(leaf) = leaves.get(Path::new(src)) {
                *b = Value::String(format!("{}:{rest}", leaf.display()));
            }
        }
    }
    if let Some(mounts) = host.get_mut("Mounts").and_then(Value::as_array_mut) {
        for m in mounts.iter_mut() {
            if m["Type"] != "bind" {
                continue;
            }
            let src = m["Source"].as_str().map(PathBuf::from);
            if let Some(leaf) = src.and_then(|s| leaves.get(&s)) {
                m["Source"] = Value::String(leaf.display().to_string());
            }
        }
    }
}

// ---- POSIX ACLs, as the raw xattr format ----

const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;
const ACL_UNDEFINED_ID: u32 = u32::MAX;

/// The access ACL a moved tree gets: owner and both named users `rwx`
/// (or `rw-` on a file), group and other keep their mode bits.
pub fn acl_bytes(mode: u32, job_uid: u32, is_dir: bool) -> Vec<u8> {
    let full: u16 = if is_dir { 7 } else { 6 };
    let mut users = vec![(CHILD_UID, full)];
    if job_uid != CHILD_UID {
        users.push((job_uid, full));
    }
    users.sort();
    let mut entries = vec![(
        ACL_USER_OBJ,
        ((mode >> 6) & 7) as u16 | full,
        ACL_UNDEFINED_ID,
    )];
    for (uid, perm) in users {
        entries.push((ACL_USER, perm, uid));
    }
    entries.push((ACL_GROUP_OBJ, ((mode >> 3) & 7) as u16, ACL_UNDEFINED_ID));
    entries.push((ACL_MASK, 7, ACL_UNDEFINED_ID));
    entries.push((ACL_OTHER, (mode & 7) as u16, ACL_UNDEFINED_ID));
    let mut out = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in entries {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

/// True when the access ACL on `path` names `uid`.
pub fn acl_names_uid(path: &Path, uid: u32) -> bool {
    let c = cstr(path);
    let name = CString::new("system.posix_acl_access").unwrap();
    let mut buf = vec![0u8; 512];
    // SAFETY: valid strings and buffer; result checked.
    let n = unsafe {
        libc::lgetxattr(
            c.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 4 {
        return false;
    }
    buf[4..n as usize].chunks(8).any(|e| {
        u16::from_le_bytes([e[0], e[1]]) == ACL_USER
            && u32::from_le_bytes([e[4], e[5], e[6], e[7]]) == uid
    })
}

fn set_acl(fd: &OwnedFd, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let n = CString::new(name).unwrap();
    // SAFETY: a valid fd, name and buffer; result checked.
    let r = unsafe {
        libc::fsetxattr(
            fd.as_raw_fd(),
            n.as_ptr(),
            bytes.as_ptr().cast(),
            bytes.len(),
            0,
        )
    };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Apply the ACLs to `dir` and everything under it, never following a
/// symlink. Entries the job does not own (written by a child earlier) keep
/// what they have.
fn grant_tree(dir: &OwnedFd, job_uid: u32) -> Result<(), String> {
    let st = fstat(dir).map_err(|e| e.to_string())?;
    set_acl(
        dir,
        "system.posix_acl_access",
        &acl_bytes(st.st_mode, job_uid, true),
    )
    .map_err(|e| format!("cannot set an ACL (does this filesystem support POSIX ACLs?): {e}"))?;
    set_acl(
        dir,
        "system.posix_acl_default",
        &acl_bytes(0o755, job_uid, true),
    )
    .map_err(|e| format!("cannot set a default ACL: {e}"))?;
    // List the directory through its own fd, so a renamed path cannot
    // redirect the walk.
    let listing = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))
        .map_err(|e| e.to_string())?;
    for entry in listing.flatten() {
        let name = entry.file_name();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let flags = if ft.is_dir() {
            libc::O_RDONLY | libc::O_DIRECTORY
        } else if ft.is_file() {
            libc::O_RDONLY
        } else {
            continue;
        };
        let Ok(fd) = open_beneath(dir, Path::new(&name), flags | libc::O_NOFOLLOW) else {
            continue;
        };
        let Ok(est) = fstat(&fd) else { continue };
        if est.st_uid != job_uid {
            continue;
        }
        if ft.is_dir() {
            grant_tree(&fd, job_uid)?;
        } else {
            set_acl(
                &fd,
                "system.posix_acl_access",
                &acl_bytes(est.st_mode, job_uid, false),
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
