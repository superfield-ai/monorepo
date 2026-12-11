//! Run a test service as a plain process of the invoking user, with no root, no namespaces, and no admin setup.
//!
//! A stock host does not let an ordinary binary make a user namespace, so the launcher cannot run there. The test
//! services (Postgres, Greenmail) need none of it. This module takes the pinned image from the user's cache, unpacks
//! its layers into one directory (`Image`), and points every program in it at the image's own dynamic loader and
//! libraries (`retarget::tree`), so the host's libc is never mixed in, also in a program that another one starts. Each service gets a run
//! directory of its own, and its process joins a child of the user's delegated cgroup subtree (`user@<uid>.service`
//! under systemd), where memory and pid limits apply (docs/design/runtime.md, "Test services without root").
//!
//! The cache is `$MELT_TEST_RUNTIME_ROOT`, else `$XDG_CACHE_HOME/melt`, else `$HOME/.cache/melt`.
//! `images/` is a digest-verified OCI store, `rootfs/<digest>.exec/` the flattened image with its programs pointed
//! at its own loader, `run/<pid>-<n>/` one service. A `rootfs/<digest>/` of an older build is left to that build.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use crate::cgroup::Cgroup;
use crate::launch::Limits;
use crate::store::ImageStore;
use crate::{sys, testrt, unpack};

/// Set to `1` to run without cgroup limits on a host where no writable cgroup is delegated to the user.
pub const ALLOW_NO_CGROUP: &str = "MELT_TEST_ALLOW_NO_CGROUP";
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
const LIMITS: Limits = Limits {
    memory_bytes: Some(4 << 30),
    pids: Some(2048),
    cpu_millis: None,
};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static SEQ: AtomicUsize = AtomicUsize::new(0);

/// Plain mode is for an ordinary user. Root takes the container path, and Postgres refuses to run as root anyway.
pub(crate) fn applies() -> bool {
    sys::geteuid() != 0
}

/// Services of this process that run now.
pub(crate) fn running() -> usize {
    LIVE.load(Ordering::SeqCst)
}

struct Shared {
    base: PathBuf,
    store: ImageStore,
    /// Where child cgroups go, or why there is none.
    cgroups: std::result::Result<PathBuf, String>,
    /// Services a dead process left behind, removed when the cache was first used.
    swept: usize,
}

static SHARED: OnceLock<std::result::Result<Shared, String>> = OnceLock::new();

fn shared() -> std::result::Result<&'static Shared, String> {
    SHARED.get_or_init(open).as_ref().map_err(|e| e.clone())
}

pub(crate) fn base_dir() -> std::result::Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("MELT_TEST_RUNTIME_ROOT") {
        let p = PathBuf::from(p);
        if !p.is_absolute() {
            return Err(format!(
                "MELT_TEST_RUNTIME_ROOT must be an absolute path, not {}",
                p.display()
            ));
        }
        return Ok(p);
    }
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(x).join("melt"));
    }
    match std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        Some(h) => Ok(PathBuf::from(h).join(".cache/melt")),
        None => {
            Err("no cache directory: set XDG_CACHE_HOME, HOME, or MELT_TEST_RUNTIME_ROOT".into())
        }
    }
}

fn open() -> std::result::Result<Shared, String> {
    let base = base_dir()?;
    for d in ["images", "rootfs", "run"] {
        fs::create_dir_all(base.join(d))
            .map_err(|e| format!("create {}: {e}", base.join(d).display()))?;
    }
    let store = ImageStore::open(base.join("images")).map_err(|e| e.to_string())?;
    let cgroups = delegated_root();
    let swept = sweep(&base, cgroups.as_ref().ok());
    Ok(Shared {
        base,
        store,
        cgroups,
        swept,
    })
}

/// Make sure `reference` is in the user's image store (pulled the way every test pull is, `testrt::pull`), and
/// return the store's directory, an OCI layout that `melt deploy` can import from.
pub(crate) fn pulled_store(reference: &str) -> std::result::Result<PathBuf, String> {
    let sh = shared()?;
    testrt::pull(&sh.store, reference)?;
    Ok(sh.base.join("images"))
}

/// Services a dead process left behind that were removed when the cache was first used.
pub(crate) fn swept() -> usize {
    shared().map(|s| s.swept).unwrap_or(0)
}

/// The cgroup this user may create children in: the `user@<uid>.service` ancestor of this process's own cgroup, or
/// the cgroup itself when there is no such ancestor.
pub(crate) fn delegated_root() -> std::result::Result<PathBuf, String> {
    let text =
        fs::read_to_string("/proc/self/cgroup").map_err(|e| format!("/proc/self/cgroup: {e}"))?;
    let rel = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or("this host has no cgroup v2 hierarchy for this process")?;
    let own = Path::new(CGROUP_MOUNT).join(rel.trim_start_matches('/'));
    let mut root = own.clone();
    for a in own.ancestors() {
        let n = a
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if n.starts_with("user@") && n.ends_with(".service") {
            root = a.to_path_buf();
            break;
        }
    }
    // Best effort: the controllers are normally delegated already, and this changes nothing then.
    for c in ["memory", "pids", "cpu"] {
        let _ = fs::write(root.join("cgroup.subtree_control"), format!("+{c}"));
    }
    Ok(root)
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Remove run directories and cgroups whose owning test process is gone.
fn sweep(base: &Path, cg_root: Option<&PathBuf>) -> usize {
    let mut n = 0;
    if let Some(root) = cg_root {
        if let Ok(entries) = fs::read_dir(root) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(rest) = name.strip_prefix("melt-test-") else {
                    continue;
                };
                if !owner_dead(rest) {
                    continue;
                }
                let cg = Cgroup::existing(e.path());
                cg.kill();
                let _ = cg.remove();
                n += 1;
            }
        }
    }
    // Half-unpacked images of a process that was killed: `.tmp-<pid>-<n>`.
    if let Ok(entries) = fs::read_dir(base.join("rootfs")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix(".tmp-") else {
                continue;
            };
            if owner_dead(rest) {
                let _ = fs::remove_dir_all(e.path());
                n += 1;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(base.join("run")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(pid) = name.split('-').next().and_then(|p| p.parse::<u32>().ok()) else {
                continue;
            };
            if pid_alive(pid) {
                continue;
            }
            // A server whose test process died keeps running. Its postmaster.pid names it.
            if let Ok(t) = fs::read_to_string(e.path().join("data/postmaster.pid")) {
                if let Some(p) = t.lines().next().and_then(|l| l.trim().parse::<i32>().ok()) {
                    // The pid may have been reused by an unrelated process of this user. Kill it only when it
                    // still runs a program from this cache.
                    let ours = fs::read(format!("/proc/{p}/cmdline")).is_ok_and(|c| {
                        String::from_utf8_lossy(&c).contains(&*base.to_string_lossy())
                    });
                    if ours {
                        let _ = sys::kill(p, libc::SIGKILL);
                    }
                }
            }
            let _ = fs::remove_dir_all(e.path());
            n += 1;
        }
    }
    n
}

/// The cgroup name is `melt-test-<pid>-<n>`. `rest` is `<pid>-<n>`.
fn owner_dead(rest: &str) -> bool {
    rest.split('-')
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .is_none_or(|p| !pid_alive(p))
}

/// Make sure the cache is open. Returns how many leftovers of dead processes were removed.
pub(crate) fn sweep_orphans() -> usize {
    swept()
}

/// An image unpacked for a plain process, with its programs pointed at its own loader and libraries.
#[derive(Debug)]
pub(crate) struct Image {
    pub root: PathBuf,
}

/// Pull `reference` into the user's cache when it is not there, and unpack it once. `prepare` runs once on a fresh
/// unpack, before anyone uses it, and then every program is pointed at the image's own loader and libraries.
pub(crate) fn image(
    reference: &str,
    prepare: impl FnOnce(&Image) -> std::result::Result<(), String>,
) -> std::result::Result<Image, String> {
    let sh = shared()?;
    let digest = testrt::pull(&sh.store, reference)?;
    let config = sh.store.resolve(&digest).map_err(|e| e.to_string())?;
    place(
        &sh.base.join("rootfs"),
        digest.hex(),
        reference,
        |tmp| {
            unpack::flatten(&sh.store, &config.layers, tmp)
                .map_err(|e| format!("unpack {reference}: {e}"))
        },
        prepare,
    )
}

/// Unpack (with `unpack`), prepare and retarget the image `hex` under `rootfs` once, for every thread and process
/// that asks at the same time. The steps run under an exclusive lock on `rootfs/<hex>.exec.lock`, and the ready
/// marker is checked again once the lock is held, so a second caller waits for the first one's finished tree and
/// never rewrites it while the first one does.
fn place(
    rootfs: &Path,
    hex: &str,
    reference: &str,
    unpack: impl FnOnce(&Path) -> std::result::Result<(), String>,
    prepare: impl FnOnce(&Image) -> std::result::Result<(), String>,
) -> std::result::Result<Image, String> {
    // Its own name: an older build unpacks the same digest to `rootfs/<digest>` and starts it another way.
    let root = rootfs.join(format!("{hex}.exec"));
    let ready = root.join(".melt-ready");
    if ready.is_file() {
        return Ok(Image { root });
    }
    let _one_at_a_time = lock_exclusive(&rootfs.join(format!("{hex}.exec.lock")))?;
    if ready.is_file() {
        return Ok(Image { root });
    }
    // `root` appears only by a rename of a fully unpacked directory, so one that exists without the ready marker was
    // unpacked by a caller that died before it was prepared. `prepare` is safe to repeat, one caller at a time.
    let tmp = rootfs.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let renamed = if root.is_dir() {
        Ok(())
    } else {
        let _ = fs::remove_dir_all(&tmp);
        unpack(&tmp)?;
        fs::rename(&tmp, &root)
    };
    match renamed {
        Ok(()) => {}
        // Another process unpacked it first.
        Err(_) if root.is_dir() => {
            let _ = fs::remove_dir_all(&tmp);
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("place {}: {e}", root.display()));
        }
    }
    find_loader(&root)?;
    let img = Image { root: root.clone() };
    prepare(&img)?;
    crate::retarget::tree(&root)
        .map_err(|e| format!("point {reference} at its own loader: {e}"))?;
    fs::write(&ready, b"ok").map_err(|e| format!("{}: {e}", ready.display()))?;
    Ok(img)
}

/// Open `path` (made when missing) and take an exclusive `flock` on it, waiting for any holder in this or another
/// process. The lock goes when the file is dropped.
fn lock_exclusive(path: &Path) -> std::result::Result<fs::File, String> {
    use std::os::fd::AsRawFd;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(f);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("lock {}: {e}", path.display()));
        }
    }
}

const TRIPLE: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-gnu"
} else {
    "x86_64-linux-gnu"
};

/// Follow `path` (absolute inside the image) through symbolic links that stay inside `root`.
pub(crate) fn resolve_in(root: &Path, path: &str) -> Option<PathBuf> {
    let mut pending: Vec<String> = path
        .split('/')
        .rev()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let mut cur = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match part.as_str() {
            "." => continue,
            ".." => {
                cur.pop();
                continue;
            }
            _ => {}
        }
        let next = cur.join(&part);
        let real = root.join(&next);
        match fs::symlink_metadata(&real) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    return None;
                }
                let target = fs::read_link(&real).ok()?.to_string_lossy().into_owned();
                if target.starts_with('/') {
                    cur = PathBuf::new();
                }
                pending.extend(
                    target
                        .split('/')
                        .rev()
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                );
            }
            Ok(_) => cur = next,
            Err(_) => return None,
        }
    }
    Some(root.join(cur))
}

pub(crate) fn find_loader(root: &Path) -> std::result::Result<PathBuf, String> {
    let names = [
        format!("/lib/{TRIPLE}/ld-linux-x86-64.so.2"),
        format!("/lib/{TRIPLE}/ld-linux-aarch64.so.1"),
        "/lib64/ld-linux-x86-64.so.2".to_string(),
        "/lib/ld-linux-aarch64.so.1".to_string(),
        "/lib/ld-musl-x86_64.so.1".to_string(),
    ];
    names
        .iter()
        .find_map(|n| resolve_in(root, n))
        .ok_or_else(|| {
            format!(
                "the image at {} has no dynamic loader of its own",
                root.display()
            )
        })
}

/// The library directories a glibc loader searches when nothing else names one, as paths inside an image.
pub(crate) fn standard_lib_dirs() -> [String; 4] {
    [
        format!("/lib/{TRIPLE}"),
        format!("/usr/lib/{TRIPLE}"),
        "/lib".to_string(),
        "/usr/lib".to_string(),
    ]
}

impl Image {
    /// A command that runs `binary` (a path inside the image, like `/usr/lib/postgresql/16/bin/initdb`). The kernel
    /// starts it from the tree, and its own headers name the image's loader and libraries, so nothing of the host's
    /// libc is used, and a program it starts gets the same.
    pub fn command(&self, binary: &str) -> std::result::Result<Command, String> {
        self.command_as(binary, None)
    }

    /// Like [`Image::command`], with a passwd and group view that holds the invoking uid when it has none.
    pub fn command_as(
        &self,
        binary: &str,
        identity: Option<&Identity>,
    ) -> std::result::Result<Command, String> {
        let bin = resolve_in(&self.root, binary)
            .ok_or_else(|| format!("{binary} is not in the image at {}", self.root.display()))?;
        let mut c = Command::new(bin);
        c.env_clear().env("PATH", "/usr/bin:/bin");
        if let Some(id) = identity {
            id.apply(&mut c);
        }
        Ok(c)
    }

    /// The identity to run under: `None` when the invoking uid has a passwd entry (the old path, unchanged).
    /// Otherwise files in `dir` that name the uid, plus the image's `libnss_wrapper.so` to preload. Fails loud,
    /// naming the missing piece, when the image has no such library.
    pub fn identity(&self, dir: &Path) -> std::result::Result<Option<Identity>, String> {
        self.identity_with(dir, force_identity())
    }

    fn identity_with(
        &self,
        dir: &Path,
        force: bool,
    ) -> std::result::Result<Option<Identity>, String> {
        let uid = unsafe { libc::geteuid() };
        if !force && uid_has_entry(uid) {
            return Ok(None);
        }
        if self.nss_wrapper().is_none() {
            return Err(format!(
                "uid {uid} has no passwd entry and the image at {} has no {NSS_WRAPPER} to supply one",
                self.root.display()
            ));
        }
        self.supply_identity(dir).map(Some)
    }

    /// The identity for a service whose programs read the image's own user database, as on the unprivileged tier,
    /// where the path supervisor sends `/etc/passwd` to the image's file. The service runs as the invoking uid,
    /// which the image's file seldom names. `None` when the image's file names the uid, or when the image has no
    /// `libnss_wrapper.so`: a program that never looks its user up runs as before, and one that does fails with its
    /// own message ("could not look up effective user ID"). `MELT_TEST_NO_IDENTITY=1` never supplies one (the
    /// defeat run).
    pub(crate) fn service_identity(
        &self,
        dir: &Path,
    ) -> std::result::Result<Option<Identity>, String> {
        // SAFETY: geteuid and getegid have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        self.service_identity_for(dir, uid, gid)
    }

    /// [`Image::service_identity`] for a service that runs as `uid` and `gid`, an account of its own
    /// (`ServiceSpec::own_account`), and not as the invoking user.
    pub(crate) fn service_identity_for(
        &self,
        dir: &Path,
        uid: u32,
        gid: u32,
    ) -> std::result::Result<Option<Identity>, String> {
        if no_identity() || self.names_uid(uid) || self.nss_wrapper().is_none() {
            return Ok(None);
        }
        self.supply_identity_for(dir, uid, gid).map(Some)
    }

    /// Whether the image's own `/etc/passwd` has an entry for `uid`.
    fn names_uid(&self, uid: u32) -> bool {
        let uid = uid.to_string();
        resolve_in(&self.root, "/etc/passwd")
            .and_then(|p| fs::read_to_string(p).ok())
            .is_some_and(|text| {
                text.lines()
                    .any(|l| l.split(':').nth(2) == Some(uid.as_str()))
            })
    }

    fn nss_wrapper(&self) -> Option<PathBuf> {
        [
            format!("/usr/lib/{TRIPLE}/{NSS_WRAPPER}"),
            format!("/lib/{TRIPLE}/{NSS_WRAPPER}"),
            format!("/usr/lib/{NSS_WRAPPER}"),
        ]
        .iter()
        .find_map(|n| resolve_in(&self.root, n))
        .filter(|p| p.is_file())
    }

    /// Write a passwd and a group file in `dir` that name the invoking uid and gid, with `dir` as the home.
    fn supply_identity(&self, dir: &Path) -> std::result::Result<Identity, String> {
        // SAFETY: geteuid and getegid have no preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        self.supply_identity_for(dir, uid, gid)
    }

    fn supply_identity_for(
        &self,
        dir: &Path,
        uid: u32,
        gid: u32,
    ) -> std::result::Result<Identity, String> {
        let passwd = dir.join("nss-passwd");
        let group = dir.join("nss-group");
        let home = dir.to_string_lossy();
        fs::write(&passwd, passwd_line(uid, gid, &home))
            .map_err(|e| format!("{}: {e}", passwd.display()))?;
        fs::write(&group, group_line(gid)).map_err(|e| format!("{}: {e}", group.display()))?;
        Ok(Identity { passwd, group })
    }
}

/// The image's `libnss_wrapper.so`, preloaded by name: an image program finds it in the image through its
/// `DT_RPATH`, and a host program that inherits the variable (the `sh` that `initdb` runs) finds the host's own copy
/// or none, never the image's.
const NSS_WRAPPER: &str = "libnss_wrapper.so";

/// A passwd and group view that holds the invoking uid, for a process whose uid has no passwd entry. `initdb` and
/// `postgres` call `getpwuid(geteuid())` and stop with "could not look up effective user ID" otherwise.
/// The image's `libnss_wrapper.so` serves the files named here.
#[derive(Debug)]
pub(crate) struct Identity {
    passwd: PathBuf,
    group: PathBuf,
}

impl Identity {
    /// The variables the image's loader and `libnss_wrapper.so` read. Every program the command starts inherits them.
    pub fn apply(&self, c: &mut Command) {
        for (k, v) in self.vars() {
            c.env(k, v);
        }
    }

    /// The same variables, for a launcher that builds the environment itself (the unprivileged tier).
    pub fn vars(&self) -> [(&'static str, String); 3] {
        [
            (
                "NSS_WRAPPER_PASSWD",
                self.passwd.to_string_lossy().into_owned(),
            ),
            (
                "NSS_WRAPPER_GROUP",
                self.group.to_string_lossy().into_owned(),
            ),
            ("LD_PRELOAD", NSS_WRAPPER.to_string()),
        ]
    }
}

/// Test hook: `MELT_TEST_FORCE_IDENTITY=1` supplies the identity even for a uid that has an entry, and
/// `MELT_TEST_NO_IDENTITY=1` never supplies one (the defeat run).
fn force_identity() -> bool {
    std::env::var_os("MELT_TEST_FORCE_IDENTITY").is_some_and(|v| v == "1")
}

fn no_identity() -> bool {
    std::env::var_os("MELT_TEST_NO_IDENTITY").is_some_and(|v| v == "1")
}

/// Whether this process's own libc finds a passwd entry for `uid`.
pub(crate) fn uid_has_entry(uid: u32) -> bool {
    if no_identity() {
        return true;
    }
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let rc =
        unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut found) };
    rc == 0 && !found.is_null()
}

pub(crate) fn passwd_line(uid: u32, gid: u32, home: &str) -> String {
    format!("melt-test:x:{uid}:{gid}:melt test user:{home}:/bin/sh\n")
}

pub(crate) fn group_line(gid: u32) -> String {
    format!("melt-test:x:{gid}:\n")
}

/// A directory of one service's own, removed on drop unless it is handed on.
#[derive(Debug)]
pub(crate) struct RunDir(pub PathBuf);

impl RunDir {
    pub fn new() -> std::result::Result<RunDir, String> {
        let sh = shared()?;
        // A service of a test process that is killed dies with it, and its run directory goes.
        crate::testreap::guard(&sh.base.join("run"));
        let p = sh.base.join("run").join(format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&p).map_err(|e| format!("create {}: {e}", p.display()))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        Ok(RunDir(p))
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// How a plain service is held back by cgroup limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confinement {
    /// A child cgroup of its own with memory, pid and cpu limits.
    OwnCgroup,
    /// No cgroup of its own, but the process already runs inside one with a memory or pid limit (a container).
    InheritedLimits,
    /// No limits. Only reached when `MELT_TEST_ALLOW_NO_CGROUP=1` is set.
    None,
}

impl std::fmt::Display for Confinement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Confinement::OwnCgroup => "own cgroup limits",
            Confinement::InheritedLimits => "limits inherited from the enclosing cgroup",
            Confinement::None => "no cgroup limits",
        })
    }
}

/// A running service process, alone in a cgroup of its own when the host delegates one.
#[derive(Debug)]
pub(crate) struct Proc {
    child: Child,
    cgroup: Option<Cgroup>,
    confinement: Confinement,
    log: PathBuf,
    // Last, so the directory goes after the process is gone.
    _dir: RunDir,
}

/// A free loopback port, found by binding port zero. Another process may take it before the service does, so a
/// caller retries when the service says the address is in use.
pub(crate) fn free_port() -> std::result::Result<u16, String> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    l.local_addr().map(|a| a.port()).map_err(|e| e.to_string())
}

/// Run `cmd` (made by [`Image::command`] or another program) in the run directory's log, inside a new cgroup.
/// Takes ownership of `dir`, which is removed when the process is dropped.
pub(crate) fn spawn(dir: RunDir, cmd: Command) -> std::result::Result<Proc, String> {
    let sh = shared()?;
    let log = dir.0.join("service.log");
    let out = fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut confinement = Confinement::OwnCgroup;
    let cgroup = match &sh.cgroups {
        Ok(root) => {
            let id = format!(
                "melt-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            );
            match Cgroup::create(root, &id, &LIMITS) {
                Ok(cg) => Some(cg),
                Err(e) => {
                    let (cg, how) = no_cgroup(format!(
                        "cannot create a limited cgroup under {} ({e})",
                        root.display()
                    ))?;
                    confinement = how;
                    cg
                }
            }
        }
        Err(e) => {
            let (cg, how) = no_cgroup(e.clone())?;
            confinement = how;
            cg
        }
    };
    // Join the cgroup from the shell, before the program runs, so every child of the service is inside it.
    let mut run = match &cgroup {
        Some(cg) => {
            let mut c = Command::new("/bin/sh");
            c.arg("-c")
                .arg(r#"echo $$ > "$0" && exec "$@""#)
                .arg(cg.path().join("cgroup.procs"))
                .arg(cmd.get_program());
            c.args(cmd.get_args());
            c.env_clear();
            for (k, v) in cmd.get_envs() {
                if let Some(v) = v {
                    c.env(k, v);
                }
            }
            c
        }
        None => cmd,
    };
    run.stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .current_dir(&dir.0)
        .process_group(0);
    let child = run.spawn().map_err(|e| format!("start the service: {e}"))?;
    LIVE.fetch_add(1, Ordering::SeqCst);
    Ok(Proc {
        child,
        cgroup,
        confinement,
        log,
        _dir: dir,
    })
}

/// What to do when no child cgroup can be made. A process already inside a cgroup with a memory or pid limit (a
/// container whose runtime mounts the cgroup tree read-only) keeps those limits, so it is allowed. Otherwise the
/// explicit opt-out is needed, and without it the failure is loud.
fn no_cgroup(why: String) -> std::result::Result<(Option<Cgroup>, Confinement), String> {
    if enclosing_cgroup_is_limited() {
        return Ok((None, Confinement::InheritedLimits));
    }
    if std::env::var(ALLOW_NO_CGROUP).is_ok_and(|v| v == "1") {
        return Ok((None, Confinement::None));
    }
    Err(format!(
        "{why}. A plain test service runs in a child of the cgroup systemd delegates to the user (user@<uid>.service), \
         or inside a cgroup that already sets memory.max or pids.max. \
         Log in through systemd, or set {ALLOW_NO_CGROUP}=1 to run without memory and pid limits"
    ))
}

/// True when this process's own cgroup sets a memory or pid limit.
fn enclosing_cgroup_is_limited() -> bool {
    let Ok(own) = fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(rel) = own.lines().find_map(|l| l.strip_prefix("0::")) else {
        return false;
    };
    let dir = Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    let read = |f: &str| fs::read_to_string(dir.join(f)).ok();
    limit_is_set(read("memory.max").as_deref()) || limit_is_set(read("pids.max").as_deref())
}

/// A cgroup limit file holds `max` when unlimited. Anything else that is present is a limit.
fn limit_is_set(content: Option<&str>) -> bool {
    content.is_some_and(|c| !c.trim().is_empty() && c.trim() != "max")
}

impl Proc {
    pub fn confinement(&self) -> Confinement {
        self.confinement
    }

    /// The service's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn log_tail(&self, max: usize) -> String {
        let mut text = String::new();
        if let Ok(mut f) = fs::File::open(&self.log) {
            let _ = f.read_to_string(&mut text);
        }
        let start = text.len().saturating_sub(max);
        let start = (start..=text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        text[start..].to_string()
    }

    /// The service's data directory root and logs live in the run directory.
    pub fn dir(&self) -> &Path {
        &self._dir.0
    }
}

/// How long a service gets to shut down after `SIGINT` before it is killed.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

impl Drop for Proc {
    fn drop(&mut self) {
        // Ask first. `SIGINT` is Postgres's fast shutdown: it ends the sessions, flushes, and removes its System V
        // shared memory segment. A `SIGKILL` leaves that segment behind, and about a hundred test runs fill the
        // host's limit (4096) so that `initdb` fails. Greenmail's JVM runs its shutdown hooks on `SIGINT` too.
        let _ = sys::kill(self.child.id() as i32, libc::SIGINT);
        let deadline = std::time::Instant::now() + STOP_GRACE;
        while std::time::Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if let Some(cg) = &self.cgroup {
            if !cg.kill() {
                let _ = sys::kill(self.child.id() as i32, libc::SIGKILL);
            }
        } else {
            let _ = sys::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(cg) = &self.cgroup {
            let _ = cg.remove();
        }
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home).join("tmp").join(format!(
            "plain-unit-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_image(root: &Path) -> Image {
        Image {
            root: root.to_path_buf(),
        }
    }

    #[test]
    fn detects_a_uid_with_no_passwd_entry() {
        assert!(uid_has_entry(0), "root has an entry on every host");
        assert!(!uid_has_entry(3_999_999_999));
    }

    #[test]
    fn generated_files_name_the_uid_and_gid() {
        assert_eq!(
            passwd_line(4242, 4243, "/home/x"),
            "melt-test:x:4242:4243:melt test user:/home/x:/bin/sh\n"
        );
        assert_eq!(group_line(4243), "melt-test:x:4243:\n");
    }

    #[test]
    fn the_command_preloads_only_with_an_identity() {
        let root = scratch("identity");
        let dir = scratch("identity-run");
        let img = fake_image(&root);
        let lib_dir = root.join(format!("usr/lib/{TRIPLE}"));
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(lib_dir.join("libnss_wrapper.so"), b"x").unwrap();
        fs::write(root.join("prog"), b"x").unwrap();
        // A mapped uid (this test's own, on a normal host) takes the old path: no identity at all.
        if uid_has_entry(unsafe { libc::geteuid() }) {
            assert!(img.identity_with(&dir, false).unwrap().is_none());
        }
        let id = img.identity_with(&dir, true).unwrap().expect("forced");
        let cmd = img.command_as("/prog", Some(&id)).unwrap();
        // The program itself is started, not a loader in front of it.
        assert_eq!(Path::new(cmd.get_program()), root.join("prog"));
        assert_eq!(cmd.get_args().count(), 0);
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            })
            .collect();
        for k in ["NSS_WRAPPER_PASSWD", "NSS_WRAPPER_GROUP"] {
            assert!(envs.iter().any(|(n, _)| n == k), "{k} missing");
        }
        // By name, so a host program that inherits it never loads the image's copy.
        assert!(
            envs.contains(&("LD_PRELOAD".into(), "libnss_wrapper.so".into())),
            "{envs:?}"
        );
        let old = img.command_as("/prog", None).unwrap();
        assert!(old
            .get_envs()
            .all(|(k, _)| k != "NSS_WRAPPER_PASSWD" && k != "LD_PRELOAD"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_service_gets_an_identity_when_the_image_does_not_name_its_uid() {
        let root = scratch("svc-identity");
        let dir = scratch("svc-identity-run");
        let img = fake_image(&root);
        let uid = unsafe { libc::geteuid() };
        let etc = root.join("etc");
        fs::create_dir_all(&etc).unwrap();
        // No libnss_wrapper.so in the image: nothing is supplied, and nothing fails.
        fs::write(
            etc.join("passwd"),
            "postgres:x:999:999::/var/lib/postgresql:/bin/bash\n",
        )
        .unwrap();
        assert!(img.service_identity(&dir).unwrap().is_none());
        let lib_dir = root.join(format!("usr/lib/{TRIPLE}"));
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(lib_dir.join("libnss_wrapper.so"), b"x").unwrap();
        // The image's own file does not name this uid (the host's file is never read): the wrapper serves it.
        if uid != 999 {
            let id = img.service_identity(&dir).unwrap().expect("supplied");
            let vars = id.vars();
            assert_eq!(vars[2], ("LD_PRELOAD", "libnss_wrapper.so".to_string()));
            let passwd = fs::read_to_string(dir.join("nss-passwd")).unwrap();
            assert!(passwd.contains(&format!(":x:{uid}:")), "{passwd}");
        }
        // The image's file names the uid: the image's own entry is used.
        fs::write(
            etc.join("passwd"),
            format!("app:x:{uid}:{uid}::/home/app:/bin/sh\n"),
        )
        .unwrap();
        assert!(img.service_identity(&dir).unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_without_the_library_fails_loud_for_an_unmapped_uid() {
        let root = scratch("nolib");
        let dir = scratch("nolib-run");
        let r = fake_image(&root).identity_with(&dir, true);
        assert!(r.unwrap_err().contains("libnss_wrapper.so"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_removes_dead_unpacks_and_spares_a_reused_pid() {
        let base = scratch("sweep");
        fs::create_dir_all(base.join("rootfs/.tmp-4000000-0/x")).unwrap();
        fs::create_dir_all(base.join(format!("rootfs/.tmp-{}-0", std::process::id()))).unwrap();
        // A dead run whose postmaster.pid names an unrelated live process of this user.
        let mut bystander = Command::new("sleep").arg("30").spawn().unwrap();
        let run = base.join("run/4000000-0/data");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("postmaster.pid"), format!("{}\n", bystander.id())).unwrap();
        sweep(&base, None);
        assert!(
            !base.join("rootfs/.tmp-4000000-0").exists(),
            "dead unpack kept"
        );
        assert!(
            base.join(format!("rootfs/.tmp-{}-0", std::process::id()))
                .exists(),
            "a live process's unpack was removed"
        );
        assert!(!base.join("run/4000000-0").exists());
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "an unrelated process was killed"
        );
        let _ = bystander.kill();
        let _ = bystander.wait();
        let _ = fs::remove_dir_all(&base);
    }

    /// The libraries and loader `bin` maps, as `ldd` names them.
    fn libs_of(bin: &str) -> Vec<PathBuf> {
        let out = Command::new("ldd").arg(bin).output().unwrap();
        assert!(out.status.success(), "ldd {bin}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let p = match l.split_once("=>") {
                    Some((_, rest)) => rest.split_whitespace().next(),
                    None => l.split_whitespace().next(),
                }?;
                p.starts_with('/').then(|| PathBuf::from(p))
            })
            .collect()
    }

    /// A small image: some of the host's programs under `/bin`, their libraries and loader under `/lib/<triple>`.
    /// Enough files that one caller's retarget is still running when another one starts.
    fn small_image(dst: &Path) -> std::result::Result<(), String> {
        let lib = dst.join(format!("lib/{TRIPLE}"));
        fs::create_dir_all(dst.join("bin")).map_err(|e| e.to_string())?;
        fs::create_dir_all(&lib).map_err(|e| e.to_string())?;
        for bin in [
            "cat", "ls", "true", "false", "echo", "sleep", "env", "mkdir",
        ] {
            let host = format!("/bin/{bin}");
            fs::copy(&host, dst.join("bin").join(bin)).map_err(|e| e.to_string())?;
            for l in libs_of(&host) {
                fs::copy(&l, lib.join(l.file_name().unwrap())).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    const RACE_ROOTFS: &str = "MELT_TEST_PLACE_RACE_ROOTFS";

    /// Eight threads behind a barrier place one digest at once. Run alone it uses its own directory. Run by
    /// [`two_processes_placing_one_digest_both_succeed`] it uses theirs, shared with the other process.
    #[test]
    fn eight_threads_placing_one_digest_all_succeed_and_prepare_once() {
        let shared = std::env::var_os(RACE_ROOTFS).map(PathBuf::from);
        let rootfs = shared.clone().unwrap_or_else(|| scratch("race"));
        let hex = "0".repeat(64);
        let prepared = rootfs.join("prepared");
        let barrier = std::sync::Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        place(&rootfs, &hex, "small", small_image, |img| {
                            let mut f = fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&prepared)
                                .map_err(|e| e.to_string())?;
                            std::io::Write::write_all(&mut f, b"x\n").map_err(|e| e.to_string())?;
                            fs::write(img.root.join("prepared-by"), std::process::id().to_string())
                                .map_err(|e| e.to_string())
                        })
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in &results {
            let img = r
                .as_ref()
                .unwrap_or_else(|e| panic!("a caller failed: {e}"));
            assert_eq!(img.root, rootfs.join(format!("{hex}.exec")));
        }
        let root = rootfs.join(format!("{hex}.exec"));
        assert!(root.join(".melt-ready").is_file(), "no ready marker");
        // Every program in the finished tree runs with the tree's own loader.
        let out = Command::new(root.join("bin/echo"))
            .arg("hi")
            .env_clear()
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        if shared.is_none() {
            let n = fs::read_to_string(&prepared).unwrap().lines().count();
            assert_eq!(n, 1, "prepare ran {n} times for one digest");
            let _ = fs::remove_dir_all(&rootfs);
        }
    }

    /// Two processes each run the eight-thread test on one shared directory at once.
    #[test]
    fn two_processes_placing_one_digest_both_succeed() {
        if std::env::var_os(RACE_ROOTFS).is_some() {
            return;
        }
        let rootfs = scratch("race-procs");
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..2)
            .map(|_| {
                Command::new(&exe)
                    .args([
                        "--exact",
                        "plain::tests::eight_threads_placing_one_digest_all_succeed_and_prepare_once",
                        "--test-threads=1",
                    ])
                    .env(RACE_ROOTFS, &rootfs)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for c in children {
            let out = c.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{text}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(text.contains("1 passed"), "the child ran no test: {text}");
        }
        let n = fs::read_to_string(rootfs.join("prepared"))
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            n, 1,
            "prepare ran {n} times for one digest across two processes"
        );
        let _ = fs::remove_dir_all(&rootfs);
    }
}

#[cfg(test)]
mod confinement_tests {
    use super::limit_is_set;

    #[test]
    fn only_a_present_non_max_value_is_a_limit() {
        assert!(limit_is_set(Some("8589934592\n")));
        assert!(limit_is_set(Some("512")));
        assert!(!limit_is_set(Some("max\n")));
        assert!(!limit_is_set(Some("")));
        assert!(!limit_is_set(None));
    }
}
