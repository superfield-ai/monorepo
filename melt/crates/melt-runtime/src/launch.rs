//! Launch one container: a cgroup, a `clone(2)` into new namespaces, an overlay root, `pivot_root`, and `execve`.
//!
//! The child runs between `clone` and `execve` in a copy of a multi-threaded process, and a raw `clone` skips
//! glibc's fork handlers, so the child must not allocate or take a lock. Everything it needs is built into a
//! [`Plan`] before `clone`. It reports a failure as an eight-byte (step, errno) record on a close-on-exec pipe;
//! end of file on that pipe means `execve` succeeded.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};

use crate::cgroup::Cgroup;
use crate::usage::Usage;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::net;
use crate::seccomp::{self, Programs};
use crate::store::{ImageStore, ResolvedImage};
use crate::sys::{self, cstr, WaitStatus};
use crate::unpack::{ensure_layer, remove_tree};
use crate::unpriv::Tier;
use crate::users;
use fastenv::oci_image::Config;

/// Which network namespace the container gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// A new network namespace with only `lo`, brought up. The launcher reaches it through `setns`.
    #[default]
    Private,
    /// The host's network namespace.
    Host,
    /// A veth pair on the runtime root's bridge. The container reaches the peers it names, and they reach it, by
    /// name. The host has no route to it. See `net.rs`.
    Bridge,
}

/// cgroup v2 limits. `None` leaves the controller's default (no limit).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// `memory.max`, in bytes. Swap is set to zero alongside it.
    pub memory_bytes: Option<u64>,
    /// `pids.max`.
    pub pids: Option<u64>,
    /// `cpu.max`, in thousandths of one CPU.
    pub cpu_millis: Option<u64>,
}

/// A host directory bind-mounted into a container. A volume is read-write. A secret mount is read-only.
///
/// The source is cloned into a detached mount before the root changes, and moved onto the target after it, so a
/// symbolic link in the image can never send the target to the host's file system. The mount is `nosuid` and
/// `nodev`. The target's parent directories are made as needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    /// An existing directory on the host, as an absolute path with no symbolic link as its last part.
    pub source: PathBuf,
    /// Where it appears in the container: an absolute path with no `.` or `..`, and not under `/proc`, `/sys`,
    /// or `/dev`.
    pub target: String,
    pub read_only: bool,
}

/// The most mounts one container takes. The child holds their descriptors in a fixed array.
pub const MAX_MOUNTS: usize = 16;

/// How PID 1 of a container ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// PID 1 ended while it was not this process's child: it was adopted after a runtime restart, and whoever
    /// reaped it holds the status.
    Unobserved,
}

impl Exit {
    /// Exit code zero: the service shut itself down.
    pub fn is_clean(&self) -> bool {
        *self == Exit::Code(0)
    }
}

impl From<WaitStatus> for Exit {
    fn from(w: WaitStatus) -> Exit {
        match w {
            WaitStatus::Exited(c) => Exit::Code(c),
            WaitStatus::Signaled(s) => Exit::Signal(s),
        }
    }
}

/// The command line of a container: the entrypoint (the spec's, else the image's), then the arguments (the spec's,
/// else the image's `Cmd`). A spec entrypoint without arguments drops the image's `Cmd`, as `docker run
/// --entrypoint` does, because that `Cmd` was written for the image's own entrypoint. Every tier uses this.
pub(crate) fn command_line(
    process: Option<&Config>,
    entrypoint: Option<&[String]>,
    args: Option<&[String]>,
) -> Vec<String> {
    let mut argv: Vec<String> = match entrypoint {
        Some(e) => e.to_vec(),
        None => process
            .and_then(|p| p.entrypoint.clone())
            .unwrap_or_default(),
    };
    match args {
        Some(a) => argv.extend(a.iter().cloned()),
        None if entrypoint.is_some() => {}
        None => argv.extend(process.and_then(|p| p.cmd.clone()).unwrap_or_default()),
    }
    argv
}

pub(crate) struct LaunchSpec<'a> {
    pub id: String,
    pub hostname: String,
    pub image: &'a ResolvedImage,
    pub args: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    pub limits: Limits,
    pub network: Network,
    /// The bridged peers this container may reach, by name. Only `Network::Bridge` reads it.
    pub peers: Vec<String>,
    pub read_only_root: bool,
    /// Replaces the image's `User` when set. The same rules apply (`name[:group]` or `uid[:gid]`).
    pub user: Option<String>,
    pub mounts: Vec<Mount>,
}

// Docker's default capability set, so ordinary images run (docs/design/runtime.md).
const KEEP_CAPS: &[u32] = &[
    0,  // CHOWN
    1,  // DAC_OVERRIDE
    3,  // FOWNER
    4,  // FSETID
    5,  // KILL
    6,  // SETGID
    7,  // SETUID
    8,  // SETPCAP
    10, // NET_BIND_SERVICE
    13, // NET_RAW
    18, // SYS_CHROOT
    27, // MKNOD
    29, // AUDIT_WRITE
    31, // SETFCAP
];

/// The default capability mask, as `/proc/<pid>/status` prints `CapEff` for a root process.
pub fn default_capabilities() -> u64 {
    KEEP_CAPS.iter().fold(0u64, |m, c| m | (1 << c))
}

const STEPS: &[&str] = &[
    "wait for the parent",
    "enter a cgroup namespace",
    "set the hostname",
    "make mounts private",
    "enter the layer directory",
    "mount the overlay root",
    "make mount points",
    "mount /proc",
    "mount /dev",
    "make device nodes",
    "mount /sys",
    "mount the cgroup file system",
    "mount /tmp and /run",
    "pivot_root",
    "detach the old root",
    "remount the root read-only",
    "bring up loopback",
    "redirect stdio",
    "set no_new_privs",
    "drop bounding capabilities",
    "switch user",
    "set capabilities",
    "enter the working directory",
    "execve the entrypoint",
    "mount /dev/pts",
    "install the seccomp filter",
    "close inherited descriptors",
    "mount a directory into the container",
];
const S_WAIT: u32 = 0;
const S_CGROUPNS: u32 = 1;
const S_HOSTNAME: u32 = 2;
const S_PRIVATE: u32 = 3;
const S_LAYERS: u32 = 4;
const S_OVERLAY: u32 = 5;
const S_MKDIR: u32 = 6;
const S_PROC: u32 = 7;
const S_DEV: u32 = 8;
const S_DEVNODES: u32 = 9;
const S_SYS: u32 = 10;
const S_CGROUP: u32 = 11;
const S_TMP: u32 = 12;
const S_PIVOT: u32 = 13;
const S_OLDROOT: u32 = 14;
const S_READONLY: u32 = 15;
const S_LOOPBACK: u32 = 16;
const S_STDIO: u32 = 17;
const S_NNP: u32 = 18;
const S_BOUNDING: u32 = 19;
const S_USER: u32 = 20;
const S_CAPS: u32 = 21;
const S_WORKDIR: u32 = 22;
const S_EXEC: u32 = 23;
const S_PTS: u32 = 24;
const S_SECCOMP: u32 = 25;
const S_CLOSEFDS: u32 = 26;
const S_BIND: u32 = 27;

// The new mount API (Linux 5.2). These numbers are the same on every architecture.
const SYS_OPEN_TREE: libc::c_long = 428;
const SYS_MOVE_MOUNT: libc::c_long = 429;
const OPEN_TREE_CLONE: libc::c_ulong = 1;
const OPEN_TREE_CLOEXEC: libc::c_ulong = libc::O_CLOEXEC as libc::c_ulong;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_ulong = 4;

/// One mount, ready for the child: no allocation is left to do.
struct Bind {
    source: CString,
    target: CString,
    /// Every directory from the first part of the target down to the target itself.
    mkdirs: Vec<CString>,
    read_only: bool,
}

struct Device {
    path: CString,
    major: u32,
    minor: u32,
}

/// Everything the child needs, built before `clone` so the child never allocates.
struct Plan {
    layers_dir: CString,
    rootfs: CString,
    overlay_opts: CString,
    hostname: CString,
    mkdirs: Vec<CString>,
    proc_dir: CString,
    dev_dir: CString,
    devices: Vec<Device>,
    links: Vec<(CString, CString)>,
    shm_dir: CString,
    pts_dir: CString,
    sys_dir: CString,
    cgroup_dir: CString,
    tmp_dir: CString,
    run_dir: CString,
    workdir: CString,
    candidates: Vec<CString>,
    _argv: Vec<CString>,
    argv_ptrs: Vec<*const libc::c_char>,
    _envp: Vec<CString>,
    envp_ptrs: Vec<*const libc::c_char>,
    uid: u32,
    gid: u32,
    groups: Vec<libc::gid_t>,
    seccomp: Programs,
    read_only: bool,
    private_net: bool,
    keep_caps: u64,
    cap_last: u32,
    log_fd: RawFd,
    binds: Vec<Bind>,
}

/// One launch at a time per process. A concurrent `clone` would hold a copy of this launch's error pipe until it
/// execs, which only delays end of file, but serialising keeps the reasoning simple.
static LAUNCH_LOCK: Mutex<()> = Mutex::new(());

/// A running (or exited, not yet stopped) container.
pub struct Container {
    id: String,
    pid: i32,
    /// Names PID 1 for its whole life. Signals and exit checks go through it, never through the bare number.
    pidfd: OwnedFd,
    start_time: u64,
    adopted: bool,
    /// None on the unprivileged tier when the host delegates no cgroup to the user.
    cgroup: Option<Cgroup>,
    tier: Tier,
    dir: PathBuf,
    network: Network,
    exit: Mutex<Option<Exit>>,
    cleaned: Mutex<bool>,
    /// The cgroup's usage, read when the container was cleaned up and before its cgroup was removed.
    final_usage: Mutex<Option<Box<Usage>>>,
}

impl std::fmt::Debug for Container {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Container")
            .field("id", &self.id)
            .field("pid", &self.pid)
            .finish()
    }
}

pub(crate) fn launch(
    store: &ImageStore,
    cgroup_root: &Path,
    containers: &Path,
    spec: LaunchSpec<'_>,
) -> Result<Container> {
    let mut lowers = Vec::new();
    for layer in spec.image.layers.iter().rev() {
        ensure_layer(store, layer)?;
        lowers.push(layer.digest.hex().to_string());
    }
    if lowers.is_empty() {
        return Err(Error::Invalid(format!(
            "image {} has no layers",
            spec.image.digest
        )));
    }
    let dir = containers.join(&spec.id);
    for d in ["upper", "work", "rootfs"] {
        fs::create_dir_all(dir.join(d))?;
    }
    fs::set_permissions(dir.join("upper"), fs::Permissions::from_mode(0o755))?;
    let log = File::create(dir.join("log"))?;
    // A bridged launch holds the net lock from its first lease to the policy write, so two launches never pick one
    // address, and no cleanup writes a policy that this launch is still building.
    let _net = (spec.network == Network::Bridge).then(net::lock);
    let outcome = (|| {
        let plan = plan(store, &dir, &lowers, &spec, log.as_raw_fd())?;
        let cgroup = Cgroup::create(cgroup_root, &spec.id, &spec.limits)?;
        let join = |pid: i32| -> Result<()> {
            if spec.network != Network::Bridge {
                return Ok(());
            }
            let bridge = net::bridge(containers);
            net::ensure_bridge(&bridge)?;
            let taken = net::leases(containers)?;
            let address = net::allocate(&bridge, &taken)?;
            net::write_lease(
                &dir,
                &net::Lease {
                    name: spec.hostname.clone(),
                    address,
                    peers: spec.peers.clone(),
                    serial: net::next_serial(&taken),
                    retiring: false,
                },
            )?;
            net::attach(&bridge, &spec.id, pid, address)?;
            net::sync(&bridge, containers)
        };
        match spawn(&plan, &cgroup, spec.network, join) {
            Ok(pid) => {
                // PID 1 is our unreaped child, so the number cannot be reused before these two calls.
                let identity = sys::pidfd_open(pid).and_then(|fd| Ok((fd, sys::start_time(pid)?)));
                let (pidfd, start_time) = match identity {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = sys::kill(pid, libc::SIGKILL);
                        let _ = sys::waitpid(pid, true);
                        let _ = cgroup.remove();
                        return Err(e.into());
                    }
                };
                Ok(Container {
                    id: spec.id.clone(),
                    pid,
                    pidfd,
                    start_time,
                    adopted: false,
                    cgroup: Some(cgroup),
                    tier: Tier::Root,
                    dir: dir.clone(),
                    network: spec.network,
                    exit: Mutex::new(None),
                    cleaned: Mutex::new(false),
                    final_usage: Mutex::new(None),
                })
            }
            Err(e) => {
                let _ = cgroup.remove();
                Err(e)
            }
        }
    })();
    if outcome.is_err() {
        let _ = remove_tree(&dir);
    }
    outcome
}

fn plan(
    store: &ImageStore,
    dir: &Path,
    lowers: &[String],
    spec: &LaunchSpec<'_>,
    log_fd: RawFd,
) -> Result<Plan> {
    let rootfs = dir.join("rootfs");
    let opts = format!(
        "lowerdir={},upperdir={},workdir={}",
        lowers.join(":"),
        dir.join("upper").display(),
        dir.join("work").display()
    );
    // The kernel copies at most one page of mount options.
    if opts.len() >= 4000 {
        return Err(Error::Unsupported(format!(
            "image {} has too many layers ({}) for one overlay mount",
            spec.image.digest,
            lowers.len()
        )));
    }
    let process = spec.image.process();
    let argv = command_line(process, spec.entrypoint.as_deref(), spec.args.as_deref());
    if argv.is_empty() {
        return Err(Error::Invalid(format!(
            "image {} has no entrypoint or cmd, and no arguments were given",
            spec.image.digest
        )));
    }
    let mut env: Vec<(String, String)> = Vec::new();
    for kv in process.and_then(|p| p.env.clone()).unwrap_or_default() {
        if let Some((k, v)) = kv.split_once('=') {
            set_env(&mut env, k, v);
        }
    }
    for (k, v) in &spec.env {
        if k.is_empty() || k.contains('=') {
            return Err(Error::Invalid(format!(
                "environment name {k:?} is not valid"
            )));
        }
        set_env(&mut env, k, v);
    }
    if !env.iter().any(|(k, _)| k == "PATH") {
        set_env(
            &mut env,
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
    }
    let layer_dirs: Vec<PathBuf> = lowers
        .iter()
        .map(|hex| store.root().join("layers").join(hex))
        .collect();
    let image_user = process.and_then(|p| p.user.clone());
    let user = users::resolve(
        spec.user.as_deref().or(image_user.as_deref()).unwrap_or(""),
        &layer_dirs,
    )?;
    if !env.iter().any(|(k, _)| k == "HOME") {
        set_env(&mut env, "HOME", &user.home);
    }
    let workdir = process
        .and_then(|p| p.working_dir.clone())
        .filter(|w| !w.is_empty())
        .unwrap_or_else(|| "/".into());
    if !workdir.starts_with('/') {
        return Err(Error::Invalid(format!(
            "working directory {workdir:?} is not absolute"
        )));
    }
    let path_var = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let candidates: Vec<String> = if argv[0].contains('/') {
        vec![argv[0].clone()]
    } else {
        path_var
            .split(':')
            .filter(|d| d.starts_with('/'))
            .map(|d| format!("{}/{}", d.trim_end_matches('/'), argv[0]))
            .collect()
    };
    let c =
        |s: &str| CString::new(s).map_err(|_| Error::Invalid(format!("{s:?} holds a NUL byte")));
    let under = |rel: &str| cstr(&rootfs.join(rel)).map_err(Error::from);
    let argv_c: Vec<CString> = argv.iter().map(|a| c(a)).collect::<Result<_>>()?;
    let envp_c: Vec<CString> = env
        .iter()
        .map(|(k, v)| c(&format!("{k}={v}")))
        .collect::<Result<_>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|a| a.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut envp_ptrs: Vec<*const libc::c_char> = envp_c.iter().map(|a| a.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());
    let devices = [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
        ("tty", 5, 0),
    ]
    .iter()
    .map(|(n, major, minor)| {
        Ok(Device {
            path: under(&format!("dev/{n}"))?,
            major: *major,
            minor: *minor,
        })
    })
    .collect::<Result<Vec<_>>>()?;
    let links = [
        ("/proc/self/fd", "dev/fd"),
        ("/proc/self/fd/0", "dev/stdin"),
        ("/proc/self/fd/1", "dev/stdout"),
        ("/proc/self/fd/2", "dev/stderr"),
        ("/proc/kcore", "dev/core"),
        ("pts/ptmx", "dev/ptmx"),
    ]
    .iter()
    .map(|(target, at)| Ok((c(target)?, under(at)?)))
    .collect::<Result<Vec<_>>>()?;
    Ok(Plan {
        layers_dir: cstr(&store.root().join("layers"))?,
        rootfs: cstr(&rootfs)?,
        overlay_opts: c(&opts)?,
        hostname: c(&spec.hostname)?,
        mkdirs: ["proc", "dev", "sys", "tmp", "run"]
            .iter()
            .map(|d| under(d))
            .collect::<Result<_>>()?,
        proc_dir: under("proc")?,
        dev_dir: under("dev")?,
        devices,
        links,
        shm_dir: under("dev/shm")?,
        pts_dir: under("dev/pts")?,
        sys_dir: under("sys")?,
        cgroup_dir: under("sys/fs/cgroup")?,
        tmp_dir: under("tmp")?,
        run_dir: under("run")?,
        workdir: c(&workdir)?,
        candidates: candidates.iter().map(|s| c(s)).collect::<Result<_>>()?,
        _argv: argv_c,
        argv_ptrs,
        _envp: envp_c,
        envp_ptrs,
        uid: user.uid,
        gid: user.gid,
        groups: user.groups,
        seccomp: seccomp::default_programs()?,
        read_only: spec.read_only_root,
        private_net: spec.network == Network::Private,
        keep_caps: default_capabilities(),
        cap_last: sys::cap_last_cap(),
        log_fd,
        binds: binds_for(&spec.mounts)?,
    })
}

/// Check each mount and build what the child needs to apply it.
fn binds_for(mounts: &[Mount]) -> Result<Vec<Bind>> {
    if mounts.len() > MAX_MOUNTS {
        return Err(Error::Invalid(format!(
            "{} mounts is more than the {MAX_MOUNTS} one container takes",
            mounts.len()
        )));
    }
    let bad = |m: String| Err(Error::Invalid(m));
    let mut out: Vec<Bind> = Vec::new();
    for m in mounts {
        let Some(rest) = m.target.strip_prefix('/') else {
            return bad(format!("mount target {:?} is not absolute", m.target));
        };
        let parts: Vec<&str> = rest.split('/').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
        {
            return bad(format!(
                "mount target {:?} has an empty part, `.`, or `..`",
                m.target
            ));
        }
        if matches!(parts[0], "proc" | "sys" | "dev") {
            return bad(format!(
                "mount target {:?} is under a system directory",
                m.target
            ));
        }
        if out
            .iter()
            .any(|b| b.target.to_bytes() == m.target.as_bytes())
        {
            return bad(format!("mount target {:?} is used twice", m.target));
        }
        if !m.source.is_absolute() {
            return bad(format!(
                "mount source {} is not absolute",
                m.source.display()
            ));
        }
        match fs::symlink_metadata(&m.source) {
            Ok(md) if md.is_dir() => {}
            Ok(_) => {
                return bad(format!(
                    "mount source {} is not a directory (a symbolic link does not count)",
                    m.source.display()
                ))
            }
            Err(e) => {
                return bad(format!(
                    "mount source {} cannot be read ({e})",
                    m.source.display()
                ))
            }
        }
        let c = |s: &str| {
            CString::new(s).map_err(|_| Error::Invalid(format!("{s:?} holds a NUL byte")))
        };
        let mut mkdirs = Vec::new();
        let mut at = String::new();
        for part in &parts {
            at.push('/');
            at.push_str(part);
            mkdirs.push(c(&at)?);
        }
        out.push(Bind {
            source: cstr(&m.source)?,
            target: c(&m.target)?,
            mkdirs,
            read_only: m.read_only,
        });
    }
    Ok(out)
}

fn set_env(env: &mut Vec<(String, String)>, k: &str, v: &str) {
    match env.iter_mut().find(|(ek, _)| ek == k) {
        Some(slot) => slot.1 = v.to_string(),
        None => env.push((k.to_string(), v.to_string())),
    }
}

/// Clone the container, put it in its cgroup, run `attach` on its PID while it waits, and then release it.
fn spawn(
    plan: &Plan,
    cgroup: &Cgroup,
    network: Network,
    attach: impl FnOnce(i32) -> Result<()>,
) -> Result<i32> {
    let _one_at_a_time = LAUNCH_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let (sync_r, sync_w) = sys::pipe()?;
    let (err_r, err_w) = sys::pipe()?;
    let mut flags =
        libc::CLONE_NEWNS | libc::CLONE_NEWPID | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC;
    if network != Network::Host {
        flags |= libc::CLONE_NEWNET;
    }
    // SAFETY: a clone without CLONE_VM and with a null stack behaves like fork(2). The child only runs `child`,
    // which makes system calls on memory prepared before this point and never returns.
    let pid = unsafe {
        libc::syscall(
            libc::SYS_clone,
            (flags | libc::SIGCHLD) as libc::c_ulong,
            0usize,
            0usize,
            0usize,
            0usize,
        )
    };
    if pid < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno == libc::EPERM {
            return Err(Error::Host(
                "clone into new namespaces was refused (EPERM); the launcher needs root with CAP_SYS_ADMIN".into(),
            ));
        }
        return Err(Error::Launch {
            step: "clone",
            errno,
        });
    }
    if pid == 0 {
        // SAFETY: this is the child of the clone above.
        unsafe { child(plan, sync_r.as_raw_fd(), err_w.as_raw_fd()) }
    }
    let pid = pid as i32;
    drop(sync_r);
    drop(err_w);
    let abort = |e: Error| {
        let _ = sys::kill(pid, libc::SIGKILL);
        let _ = sys::waitpid(pid, true);
        e
    };
    if let Err(e) = cgroup.add(pid) {
        return Err(abort(Error::Host(format!(
            "cannot move the container into {} ({e})",
            cgroup.path().display()
        ))));
    }
    attach(pid).map_err(&abort)?;
    sys::write_all(&sync_w, &[1]).map_err(|e| abort(e.into()))?;
    drop(sync_w);
    let mut rec = [0u8; 8];
    let n = sys::read_full(&err_r, &mut rec).map_err(|e| abort(e.into()))?;
    match n {
        0 => Ok(pid),
        8 => {
            let step = u32::from_ne_bytes(rec[..4].try_into().unwrap());
            let errno = i32::from_ne_bytes(rec[4..].try_into().unwrap());
            let _ = sys::waitpid(pid, true);
            Err(Error::Launch {
                step: STEPS.get(step as usize).copied().unwrap_or("unknown step"),
                errno,
            })
        }
        _ => Err(abort(Error::Launch {
            step: "read the child's report",
            errno: libc::EIO,
        })),
    }
}

/// Report `step` with the current errno and exit. Async-signal-safe.
unsafe fn fail(err: RawFd, step: u32) -> ! {
    fail_with(err, step, *libc::__errno_location())
}

unsafe fn fail_with(err: RawFd, step: u32, errno: i32) -> ! {
    let mut rec = [0u8; 8];
    rec[..4].copy_from_slice(&step.to_ne_bytes());
    rec[4..].copy_from_slice(&errno.to_ne_bytes());
    libc::write(err, rec.as_ptr().cast(), 8);
    libc::_exit(127)
}

const NONE: *const libc::c_char = std::ptr::null();

unsafe fn mount(
    src: &CStr,
    target: &CStr,
    fstype: &CStr,
    flags: libc::c_ulong,
    data: Option<&CStr>,
) -> libc::c_int {
    libc::mount(
        src.as_ptr(),
        target.as_ptr(),
        fstype.as_ptr(),
        flags,
        data.map_or(std::ptr::null(), |d| d.as_ptr().cast()),
    )
}

/// The container's PID 1, between `clone` and `execve`. No allocation, no locks, no panics.
unsafe fn child(p: &Plan, sync: RawFd, err: RawFd) -> ! {
    macro_rules! must {
        ($step:expr, $call:expr) => {
            if $call < 0 {
                fail(err, $step)
            }
        };
    }
    // First, drop every descriptor the parent had open except the three this child uses. Each one is a copy, and a
    // copy of an open file keeps what is attached to it alive: a pipe's other end, or a file another component locks.
    // Most are close-on-exec, but this child runs for a while before execve, and a descriptor some library opened
    // without that flag would otherwise reach the container.
    if close_all_but(&[sync, err, p.log_fd]) < 0 {
        fail(err, S_CLOSEFDS);
    }
    libc::umask(0);
    let mut byte = 0u8;
    if libc::read(sync, (&mut byte as *mut u8).cast(), 1) != 1 {
        fail(err, S_WAIT);
    }
    libc::close(sync);
    // The parent has moved us into our cgroup. Make it the root of what we see.
    must!(S_CGROUPNS, libc::unshare(libc::CLONE_NEWCGROUP));
    must!(
        S_HOSTNAME,
        libc::sethostname(p.hostname.as_ptr(), p.hostname.as_bytes().len())
    );
    must!(
        S_PRIVATE,
        libc::mount(
            NONE,
            c"/".as_ptr(),
            NONE,
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null()
        )
    );
    // Layer directories are named relative to here, which keeps the overlay options inside one page.
    must!(S_LAYERS, libc::chdir(p.layers_dir.as_ptr()));
    must!(
        S_OVERLAY,
        mount(c"overlay", &p.rootfs, c"overlay", 0, Some(&p.overlay_opts))
    );
    for d in &p.mkdirs {
        if libc::mkdir(d.as_ptr(), 0o755) < 0 && *libc::__errno_location() != libc::EEXIST {
            fail(err, S_MKDIR);
        }
    }
    let nosuid_nodev = libc::MS_NOSUID | libc::MS_NODEV;
    must!(
        S_PROC,
        mount(
            c"proc",
            &p.proc_dir,
            c"proc",
            nosuid_nodev | libc::MS_NOEXEC,
            None
        )
    );
    must!(
        S_DEV,
        mount(
            c"tmpfs",
            &p.dev_dir,
            c"tmpfs",
            libc::MS_NOSUID | libc::MS_STRICTATIME,
            Some(c"mode=755,size=65536k")
        )
    );
    for d in &p.devices {
        must!(
            S_DEVNODES,
            libc::mknod(
                d.path.as_ptr(),
                libc::S_IFCHR | 0o666,
                libc::makedev(d.major, d.minor)
            )
        );
    }
    for (target, at) in &p.links {
        must!(S_DEVNODES, libc::symlink(target.as_ptr(), at.as_ptr()));
    }
    must!(S_DEVNODES, libc::mkdir(p.shm_dir.as_ptr(), 0o1777));
    must!(S_DEVNODES, libc::mkdir(p.pts_dir.as_ptr(), 0o755));
    must!(
        S_DEV,
        mount(
            c"shm",
            &p.shm_dir,
            c"tmpfs",
            nosuid_nodev | libc::MS_NOEXEC,
            Some(c"mode=1777,size=65536k")
        )
    );
    must!(
        S_PTS,
        mount(
            c"devpts",
            &p.pts_dir,
            c"devpts",
            libc::MS_NOSUID | libc::MS_NOEXEC,
            Some(c"newinstance,ptmxmode=0666,mode=0620,gid=5")
        )
    );
    let ro = libc::MS_RDONLY | nosuid_nodev | libc::MS_NOEXEC;
    must!(S_SYS, mount(c"sysfs", &p.sys_dir, c"sysfs", ro, None));
    must!(
        S_CGROUP,
        mount(c"cgroup", &p.cgroup_dir, c"cgroup2", ro, None)
    );
    must!(
        S_TMP,
        mount(
            c"tmpfs",
            &p.tmp_dir,
            c"tmpfs",
            nosuid_nodev,
            Some(c"mode=1777")
        )
    );
    must!(
        S_TMP,
        mount(
            c"tmpfs",
            &p.run_dir,
            c"tmpfs",
            nosuid_nodev,
            Some(c"mode=755")
        )
    );
    // Clone each mount source into a detached mount while the host's paths are still reachable. They are moved onto
    // their targets after the pivot, where a link in the image can only point inside the container.
    let mut trees = [-1 as libc::c_int; MAX_MOUNTS];
    for (slot, b) in trees.iter_mut().zip(&p.binds) {
        let fd = libc::syscall(
            SYS_OPEN_TREE,
            libc::AT_FDCWD,
            b.source.as_ptr(),
            OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC,
        ) as libc::c_int;
        must!(S_BIND, fd);
        *slot = fd;
    }
    // pivot_root(".", ".") stacks the old root on top of the new one, and the detach removes it.
    must!(S_PIVOT, libc::chdir(p.rootfs.as_ptr()));
    must!(
        S_PIVOT,
        libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) as libc::c_int
    );
    must!(S_OLDROOT, libc::umount2(c".".as_ptr(), libc::MNT_DETACH));
    must!(S_OLDROOT, libc::chdir(c"/".as_ptr()));
    for (fd, b) in trees.iter().zip(&p.binds) {
        for d in &b.mkdirs {
            if libc::mkdir(d.as_ptr(), 0o755) < 0 && *libc::__errno_location() != libc::EEXIST {
                fail(err, S_BIND);
            }
        }
        must!(
            S_BIND,
            libc::syscall(
                SYS_MOVE_MOUNT,
                *fd,
                c"".as_ptr(),
                libc::AT_FDCWD,
                b.target.as_ptr(),
                MOVE_MOUNT_F_EMPTY_PATH,
            ) as libc::c_int
        );
        libc::close(*fd);
        let mut flags = libc::MS_REMOUNT | libc::MS_BIND | nosuid_nodev;
        if b.read_only {
            flags |= libc::MS_RDONLY;
        }
        must!(
            S_BIND,
            libc::mount(NONE, b.target.as_ptr(), NONE, flags, std::ptr::null())
        );
    }
    if p.read_only {
        must!(
            S_READONLY,
            libc::mount(
                NONE,
                c"/".as_ptr(),
                NONE,
                libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                std::ptr::null()
            )
        );
    }
    if p.private_net {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        must!(S_LOOPBACK, fd);
        let mut ifr: libc::ifreq = std::mem::zeroed();
        ifr.ifr_name[0] = b'l' as libc::c_char;
        ifr.ifr_name[1] = b'o' as libc::c_char;
        must!(
            S_LOOPBACK,
            libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut ifr)
        );
        ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        must!(S_LOOPBACK, libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &ifr));
        libc::close(fd);
    }
    must!(S_STDIO, libc::dup2(p.log_fd, 1));
    must!(S_STDIO, libc::dup2(p.log_fd, 2));
    let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
    must!(S_STDIO, null);
    must!(S_STDIO, libc::dup2(null, 0));
    if null > 2 {
        libc::close(null);
    }
    must!(S_NNP, libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0));
    let mut cap = 0u32;
    while cap <= p.cap_last {
        if cap < 64 && p.keep_caps & (1u64 << cap) == 0 {
            must!(
                S_BOUNDING,
                libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0)
            );
        }
        cap += 1;
    }
    // Raw system calls, not the glibc wrappers: glibc's set*id broadcast to every thread it believes exists, and
    // after a raw clone it still believes the parent's threads exist here, so the wrappers wait forever.
    must!(
        S_USER,
        libc::syscall(libc::SYS_setgroups, p.groups.len(), p.groups.as_ptr()) as libc::c_int
    );
    must!(
        S_USER,
        libc::syscall(libc::SYS_setresgid, p.gid, p.gid, p.gid) as libc::c_int
    );
    must!(
        S_USER,
        libc::syscall(libc::SYS_setresuid, p.uid, p.uid, p.uid) as libc::c_int
    );
    if p.uid == 0 {
        // A root process keeps its capabilities across execve, so lower them to the kept set now.
        let header = CapHeader {
            version: 0x2008_0522,
            pid: 0,
        };
        let lo = p.keep_caps as u32;
        let hi = (p.keep_caps >> 32) as u32;
        let data = [
            CapData {
                effective: lo,
                permitted: lo,
                inheritable: lo,
            },
            CapData {
                effective: hi,
                permitted: hi,
                inheritable: hi,
            },
        ];
        must!(
            S_CAPS,
            libc::syscall(libc::SYS_capset, &header, data.as_ptr()) as libc::c_int
        );
    }
    must!(S_WORKDIR, libc::chdir(p.workdir.as_ptr()));
    libc::umask(0o022);
    // Last, so that nothing above runs under the filter. Installing it makes no allocation.
    for prog in [&p.seccomp.allow, &p.seccomp.clone3] {
        if let Err(e) = seccompiler::apply_filter(prog) {
            let errno = match &e {
                seccompiler::Error::Prctl(io) | seccompiler::Error::Seccomp(io) => {
                    io.raw_os_error().unwrap_or(libc::EINVAL)
                }
                _ => libc::EINVAL,
            };
            fail_with(err, S_SECCOMP, errno);
        }
    }
    let mut last = libc::ENOENT;
    for cand in &p.candidates {
        libc::execve(cand.as_ptr(), p.argv_ptrs.as_ptr(), p.envp_ptrs.as_ptr());
        let e = *libc::__errno_location();
        if e != libc::ENOENT && e != libc::ENOTDIR {
            last = e;
        }
    }
    fail_with(err, S_EXEC, last)
}

/// Close every descriptor from 3 up except those in `keep`, with `close_range(2)`. No allocation: `keep` is sorted
/// in a fixed array. Returns a negative value when a call fails.
unsafe fn close_all_but(keep: &[RawFd; 3]) -> libc::c_int {
    let mut k = *keep;
    // Three elements: a fixed sorting network.
    for (a, b) in [(0, 1), (1, 2), (0, 1)] {
        if k[a] > k[b] {
            k.swap(a, b);
        }
    }
    let mut lo: libc::c_uint = 3;
    for fd in k {
        if fd < 0 || (fd as libc::c_uint) < lo {
            continue;
        }
        if (fd as libc::c_uint) > lo
            && libc::syscall(libc::SYS_close_range, lo, fd as libc::c_uint - 1, 0) < 0
        {
            return -1;
        }
        lo = fd as libc::c_uint + 1;
    }
    libc::syscall(libc::SYS_close_range, lo, libc::c_uint::MAX, 0) as libc::c_int
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

impl Container {
    /// A container the unprivileged launcher started: its process, identified by a pidfd.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        id: String,
        pid: i32,
        pidfd: OwnedFd,
        start_time: u64,
        cgroup: Option<Cgroup>,
        tier: Tier,
        dir: PathBuf,
        network: Network,
    ) -> Container {
        Container {
            id,
            pid,
            pidfd,
            start_time,
            adopted: false,
            cgroup,
            tier,
            dir,
            network,
            exit: Mutex::new(None),
            cleaned: Mutex::new(false),
            final_usage: Mutex::new(None),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// PID 1 of the container, as the host sees it.
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// The container's cgroup. Empty when it has none: an unprivileged-tier service on a host that delegates no
    /// cgroup to the user.
    pub fn cgroup(&self) -> &Path {
        self.cgroup
            .as_ref()
            .map(|c| c.path())
            .unwrap_or(Path::new(""))
    }

    /// What the container used over its life, once it was stopped. `None` while it runs or when it has no cgroup.
    pub(crate) fn final_usage(&self) -> Option<Usage> {
        self.final_usage
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_deref()
            .cloned()
    }

    /// The launcher tier that started this container.
    pub fn tier(&self) -> Tier {
        self.tier
    }

    pub fn network(&self) -> Network {
        self.network
    }

    /// Move a bridged container's name to its replacement before it is stopped: its peers' hosts files name the
    /// replacement from now on, while the links stay, so connections it holds can finish. Any other network has
    /// nothing to move.
    pub(crate) fn retire_name(&self) -> Result<()> {
        if self.network != Network::Bridge {
            return Ok(());
        }
        let _net = net::lock();
        let containers = self.dir.parent().unwrap_or(&self.dir);
        net::retire(&net::bridge(containers), containers, &self.dir)
    }

    /// The address of a bridged container, from its lease. None for any other network.
    pub fn address(&self) -> Option<std::net::Ipv4Addr> {
        (self.network == Network::Bridge)
            .then(|| net::address_of(&self.dir))
            .flatten()
    }

    /// The service's stdout and stderr.
    pub fn log_path(&self) -> PathBuf {
        self.dir.join("log")
    }

    /// The last `n` bytes of the log, for error messages.
    pub fn log_tail(&self, n: u64) -> String {
        let Ok(mut f) = File::open(self.log_path()) else {
            return String::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(n)));
        let mut s = String::new();
        let _ = f.take(n).read_to_string(&mut s);
        s
    }

    /// The exit, if PID 1 has ended. Reaps it when it is this process's child. An adopted PID 1 that some other
    /// process reaped reports [`Exit::Unobserved`].
    pub fn try_wait(&self) -> Result<Option<Exit>> {
        let mut exit = self.exit.lock().unwrap();
        if exit.is_none() {
            match sys::waitid_pidfd(&self.pidfd) {
                Ok(Some(w)) => *exit = Some(w.into()),
                Ok(None) => {}
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    if sys::pidfd_exited(&self.pidfd)? {
                        *exit = Some(Exit::Unobserved);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(*exit)
    }

    /// Whether this container was adopted after a runtime restart rather than launched by this process.
    pub fn adopted(&self) -> bool {
        self.adopted
    }

    /// What `services/<name>.json` keeps so a later runtime can find and verify this container.
    pub(crate) fn record(&self) -> Result<ContainerRecord> {
        Ok(ContainerRecord {
            id: self.id.clone(),
            pid: self.pid,
            start_time: self.start_time,
            boot_id: sys::boot_id()?,
            network: self.network,
            tier: self.tier,
        })
    }

    /// Leave the container running and forget it, for a runtime that exits so a later one can adopt it.
    pub(crate) fn detach(self) {
        *self.cleaned.lock().unwrap_or_else(|p| p.into_inner()) = true;
    }

    /// Publish a TCP port of the container on a random port of the host's loopback (127.0.0.1), and nowhere else.
    /// The launcher listens on the host side and, for each connection, connects to `127.0.0.1:<container_port>`
    /// from a thread inside the container's network namespace, then copies bytes both ways. There is no veth, no
    /// bridge, and no firewall rule. The publication ends when the returned handle is dropped. A connection already
    /// open ends when either side closes, so stopping the container ends it.
    pub fn publish_loopback(&self, container_port: u16) -> Result<Published> {
        let ns = if self.network == Network::Host {
            None
        } else {
            if self.try_wait()?.is_some() {
                return Err(Error::Unhealthy(format!(
                    "container {} has exited",
                    self.id
                )));
            }
            let ns = File::open(format!("/proc/{}/ns/net", self.pid))?;
            // The pidfd says the number still belongs to PID 1, so the namespace just opened is its own.
            if sys::pidfd_exited(&self.pidfd)? {
                return Err(Error::Unhealthy(format!(
                    "container {} has exited",
                    self.id
                )));
            }
            Some(Arc::new(ns))
        };
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name(format!("publish-{port}"))
            .spawn(move || accept_loop(listener, ns, container_port, flag))?;
        Ok(Published {
            port,
            stop,
            thread: Some(thread),
        })
    }

    /// Write a file into the container's root as the launcher, through `/proc/<pid>/root`. The parent directory
    /// must exist. This is for trusted images and test setup: the path is resolved by the host kernel, so a symlink
    /// in the image can lead outside the container, and a path must not cross one.
    pub fn put_file(&self, path: &str, bytes: &[u8], mode: u32, uid: u32, gid: u32) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        self.needs_proc_root("put_file")?;
        if !path.starts_with('/') || path.split('/').any(|c| c == "..") {
            return Err(Error::Invalid(format!(
                "path {path:?} must be absolute with no .."
            )));
        }
        if self.try_wait()?.is_some() || sys::pidfd_exited(&self.pidfd)? {
            return Err(Error::Unhealthy(format!(
                "container {} has exited",
                self.id
            )));
        }
        let target = format!("/proc/{}/root{path}", self.pid);
        let write = || -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&target)?;
            f.write_all(bytes)?;
            std::os::unix::fs::fchown(&f, Some(uid), Some(gid))
        };
        write()?;
        Ok(())
    }

    /// Read a file out of the container's root through `/proc/<pid>/root`, with the caveat of [`Container::put_file`].
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        self.needs_proc_root("read_file")?;
        if !path.starts_with('/') || path.split('/').any(|c| c == "..") {
            return Err(Error::Invalid(format!(
                "path {path:?} must be absolute with no .."
            )));
        }
        if self.try_wait()?.is_some() || sys::pidfd_exited(&self.pidfd)? {
            return Err(Error::Unhealthy(format!(
                "container {} has exited",
                self.id
            )));
        }
        let target = format!("/proc/{}/root{path}", self.pid);
        Ok(fs::read(target)?)
    }

    /// The unprivileged tier has no mount namespace, so `/proc/<pid>/root` is the host's root, not the service's.
    fn needs_proc_root(&self, what: &str) -> Result<()> {
        if self.tier == Tier::Unprivileged {
            return Err(Error::Unsupported(format!(
                "{what} needs the service's own root, which the unprivileged tier does not have; the {} tier refuses it",
                self.tier
            )));
        }
        Ok(())
    }

    /// Run `f` inside the container's network namespace, on a short-lived thread.
    pub(crate) fn in_netns<T: Send>(&self, f: impl FnOnce() -> T + Send) -> Result<T> {
        if self.network == Network::Host {
            return Ok(f());
        }
        if self.try_wait()?.is_some() {
            return Err(Error::Unhealthy(format!(
                "container {} has exited",
                self.id
            )));
        }
        let ns = File::open(format!("/proc/{}/ns/net", self.pid))?;
        // The pidfd says whether the number still belongs to PID 1, so the namespace just opened is its own.
        if sys::pidfd_exited(&self.pidfd)? {
            return Err(Error::Unhealthy(format!(
                "container {} has exited",
                self.id
            )));
        }
        std::thread::scope(|s| {
            s.spawn(|| -> Result<T> {
                sys::setns_net(&ns)?;
                Ok(f())
            })
            .join()
            .unwrap_or_else(|_| Err(Error::Unhealthy("probe thread panicked".into())))
        })
    }

    /// `GET http://127.0.0.1:<port><path>` inside the container. Returns the status and up to 1 MiB of body.
    pub fn http_get(&self, port: u16, path: &str, timeout: Duration) -> Result<(u16, String)> {
        let url = format!("http://127.0.0.1:{port}{path}");
        self.in_netns(move || {
            let agent = ureq::AgentBuilder::new()
                .timeout(timeout)
                .redirects(0)
                .build();
            let resp = match agent.get(&url).call() {
                Ok(r) => r,
                Err(ureq::Error::Status(_, r)) => r,
                Err(e) => return Err(Error::Unhealthy(format!("GET {url}: {e}"))),
            };
            let status = resp.status();
            let mut body = String::new();
            resp.into_reader()
                .take(1 << 20)
                .read_to_string(&mut body)
                .map_err(|e| Error::Unhealthy(format!("GET {url}: {e}")))?;
            Ok((status, body))
        })?
    }

    /// A TCP connect to `127.0.0.1:<port>` inside the container.
    pub fn tcp_connect(&self, port: u16, timeout: Duration) -> Result<()> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        self.in_netns(move || {
            TcpStream::connect_timeout(&addr, timeout)
                .map(drop)
                .map_err(|e| Error::Unhealthy(format!("connect {addr}: {e}")))
        })?
    }

    /// A real Postgres login to `127.0.0.1:<port>` inside the container, verified with the supplied credential.
    pub fn postgres_ready(
        &self,
        port: u16,
        user: &str,
        database: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<()> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let user = user.to_owned();
        let database = database.to_owned();
        let password = password.to_owned();
        self.in_netns(move || {
            let options = melt_pg::ConnectOptions {
                host: "127.0.0.1".into(),
                port,
                user,
                password: melt_core::Redacted::new(password),
                database,
                timeout: Some(timeout),
                statement_timeout: None,
            };
            melt_pg::Connection::connect(&options)
                .map(|_| ())
                .map_err(|e| Error::Unhealthy(format!("postgres {addr}: {e}")))
        })?
    }

    /// A real Postgres login through the CCSD Postgres broker at `<endpoint>/.s.PGSQL.<socket>` on the host, with no
    /// password: the broker holds it and logs in upstream (ccsd ADR 0013). Made from this process, not inside the
    /// container's network namespace, because the endpoint is a host socket. Nothing here reads a password file.
    pub fn postgres_broker_ready(
        &self,
        endpoint: &Path,
        socket: u16,
        user: &str,
        database: &str,
        timeout: Duration,
    ) -> Result<()> {
        let options = melt_pg::ConnectOptions {
            host: endpoint.display().to_string(),
            port: socket,
            user: user.to_owned(),
            password: melt_core::Redacted::new(String::new()),
            database: database.to_owned(),
            timeout: Some(timeout),
            statement_timeout: None,
        };
        melt_pg::Connection::connect(&options)
            .map(|_| ())
            .map_err(|e| {
                Error::Unhealthy(format!(
                    "postgres broker {}/.s.PGSQL.{socket}: {e}",
                    endpoint.display()
                ))
            })
    }

    /// Stop the container: `SIGTERM` to PID 1 ([`Container::stop_with`] sends the image's own stop signal), then after `grace` `cgroup.kill` (or `SIGKILL`). Reaps PID 1 and
    /// removes the cgroup and the container directory.
    pub fn stop(&self, grace: Duration) -> Result<Exit> {
        self.stop_with(libc::SIGTERM, grace)
    }

    /// [`Container::stop`] with the signal the image asks for in place of `SIGTERM` (its `StopSignal`). Postgres
    /// names `SIGINT`: on `SIGTERM` it waits for every client to leave, which a pooled client never does, so the
    /// grace ran out, the kill followed, and the next start ran crash recovery.
    pub fn stop_with(&self, signal: i32, grace: Duration) -> Result<Exit> {
        let exit = self.end(signal, grace)?;
        self.cleanup()?;
        Ok(exit)
    }

    fn end(&self, signal: i32, grace: Duration) -> Result<Exit> {
        if let Some(e) = self.try_wait()? {
            return Ok(e);
        }
        let _ = sys::pidfd_send_signal(&self.pidfd, signal);
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if let Some(e) = self.try_wait()? {
                return Ok(e);
            }
            sleep(Duration::from_millis(20));
        }
        if !self.cgroup.as_ref().is_some_and(|c| c.kill()) {
            if self.tier == Tier::Unprivileged {
                // The service leads its own process group, so this takes its children too.
                let _ = sys::kill(-self.pid, libc::SIGKILL);
            }
            let _ = sys::pidfd_send_signal(&self.pidfd, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(e) = self.try_wait()? {
                return Ok(e);
            }
            if Instant::now() >= deadline {
                return Err(Error::Host(format!(
                    "container {} did not exit after SIGKILL",
                    self.id
                )));
            }
            sleep(Duration::from_millis(10));
        }
    }

    fn cleanup(&self) -> Result<()> {
        let mut cleaned = self.cleaned.lock().unwrap();
        if *cleaned {
            return Ok(());
        }
        // Once PID 1 is gone the kernel kills the rest of the PID namespace. Wait for the cgroup to empty.
        if let Some(cg) = &self.cgroup {
            // The peak and the counters die with the cgroup. Read them once it is empty and before it goes.
            if cg.wait_empty(Duration::from_secs(60)).is_ok() {
                *self.final_usage.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(Box::new(Usage::read(cg.path())));
            }
            cg.remove().map_err(|e| {
                Error::Host(format!(
                    "cgroup {} did not empty ({e})",
                    cg.path().display()
                ))
            })?;
        }
        if self.tier == Tier::Unprivileged {
            crate::unpriv::remove_container_dir(&self.dir)?;
        } else {
            remove_tree(&self.dir)?;
        }
        if self.network == Network::Bridge {
            let _net = net::lock();
            let containers = self.dir.parent().unwrap_or(&self.dir);
            net::sync(&net::bridge(containers), containers)?;
        }
        *cleaned = true;
        Ok(())
    }
}

/// The persisted identity of a running container. It names no path: the cgroup and the container directory are
/// derived from `id` under the runtime's own roots, so a forged record cannot point anywhere else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContainerRecord {
    pub id: String,
    pub pid: i32,
    pub start_time: u64,
    pub boot_id: String,
    pub network: Network,
    /// The tier that started it. A record from before tiers existed reads as the root tier.
    #[serde(default)]
    pub tier: Tier,
}

/// What a later runtime found for a recorded container.
pub(crate) enum Adoption {
    Adopted(Container),
    /// PID 1 ended while no runtime was watching, or the host rebooted.
    Dead(String),
    /// The record names a process that is not the container: a reused or foreign PID.
    Refused(String),
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn in_cgroup(cgroup: &Path, pid: i32) -> bool {
    fs::read_to_string(cgroup.join("cgroup.procs"))
        .map(|procs| procs.lines().any(|l| l.trim() == pid.to_string()))
        .unwrap_or(false)
}

fn populated(cgroup: &Path) -> bool {
    fs::read_to_string(cgroup.join("cgroup.procs"))
        .map(|procs| procs.lines().any(|l| !l.trim().is_empty()))
        .unwrap_or(false)
}

/// Verify a recorded container against the kernel and adopt it. The record's PID is accepted only when the
/// process is in the container's cgroup and has the recorded start time in this boot, checked again after a pidfd
/// pins the process, so a reused number is never adopted.
pub(crate) fn adopt(
    record: &ContainerRecord,
    cgroup_root: Option<&Path>,
    containers: &Path,
) -> Adoption {
    if !valid_id(&record.id) || record.pid <= 1 {
        return Adoption::Refused(format!(
            "the record names container {:?} with PID {}, which no runtime would write",
            record.id, record.pid
        ));
    }
    let cgroup = cgroup_root.map(|r| r.join(&record.id));
    let dir = containers.join(&record.id);
    let plain = record.tier == Tier::Unprivileged;
    // A plain service may have no cgroup. Then its start time in this boot is what names it.
    let cg_dir = cgroup.as_deref().filter(|c| !plain || c.is_dir());
    match sys::boot_id() {
        Ok(b) if b == record.boot_id => {}
        Ok(_) => return Adoption::Dead("the host rebooted since the container started".into()),
        Err(e) => return Adoption::Refused(format!("cannot read the boot id ({e})")),
    }
    let same = |pid: i32| {
        cg_dir.is_none_or(|c| in_cgroup(c, pid))
            && sys::start_time(pid).ok() == Some(record.start_time)
    };
    if !same(record.pid) {
        return if cg_dir.is_none_or(|c| !populated(c)) {
            Adoption::Dead("PID 1 ended while the runtime was down".into())
        } else {
            Adoption::Refused(format!(
                "PID {} is not the container's PID 1: it is not in {} with start time {}, so the number was reused or the record is foreign",
                record.pid,
                cg_dir.map(|c| c.display().to_string()).unwrap_or_default(),
                record.start_time
            ))
        };
    }
    let pidfd = match sys::pidfd_open(record.pid) {
        Ok(fd) => fd,
        Err(_) => return Adoption::Dead("PID 1 ended while the runtime was down".into()),
    };
    // The pidfd now pins whichever process holds the number. Check it is still the same one.
    if !same(record.pid) || sys::pidfd_exited(&pidfd).unwrap_or(true) {
        return Adoption::Dead("PID 1 ended while the runtime was being restarted".into());
    }
    Adoption::Adopted(Container {
        id: record.id.clone(),
        pid: record.pid,
        pidfd,
        start_time: record.start_time,
        adopted: true,
        cgroup: cg_dir.map(|c| Cgroup::existing(c.to_path_buf())),
        tier: record.tier,
        dir,
        network: record.network,
        exit: Mutex::new(None),
        cleaned: Mutex::new(false),
        final_usage: Mutex::new(None),
    })
}

impl Drop for Container {
    fn drop(&mut self) {
        let cleaned = *self.cleaned.lock().unwrap_or_else(|p| p.into_inner());
        if !cleaned {
            let _ = self.end(libc::SIGTERM, Duration::ZERO);
            let _ = self.cleanup();
        }
    }
}

/// A container port published on the host's loopback by [`Container::publish_loopback`]. Dropping it closes the
/// listener.
pub struct Published {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Published {
    /// The port on 127.0.0.1.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl std::fmt::Debug for Published {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Published {{ port: {} }}", self.port)
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    ns: Option<Arc<File>>,
    container_port: u16,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((client, _)) => {
                let ns = ns.clone();
                let _ = std::thread::Builder::new()
                    .name("publish-conn".into())
                    .spawn(move || relay(client, ns, container_port));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                sleep(Duration::from_millis(5));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => sleep(Duration::from_millis(50)),
        }
    }
}

/// One published connection. This thread enters the container's network namespace for good, so it only ever
/// makes this one connection, then copies bytes from the client to the service.
fn relay(client: TcpStream, ns: Option<Arc<File>>, container_port: u16) {
    if let Some(ns) = &ns {
        if sys::setns_net(&**ns).is_err() {
            return;
        }
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], container_port));
    let Ok(upstream) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else {
        return;
    };
    let _ = client.set_nonblocking(false);
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let (Ok(mut client_r), Ok(mut upstream_w)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let (mut upstream_r, mut client_w) = (upstream, client);
    let back = std::thread::spawn(move || {
        let _ = std::io::copy(&mut upstream_r, &mut client_w);
        let _ = client_w.shutdown(Shutdown::Both);
    });
    let _ = std::io::copy(&mut client_r, &mut upstream_w);
    let _ = upstream_w.shutdown(Shutdown::Both);
    let _ = back.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_capabilities_match_docker() {
        // CapEff of a root process in a Docker container with the default set.
        assert_eq!(default_capabilities(), 0x0000_0000_a804_25fb);
    }

    /// What the root tier hands to `execve`, `setresuid` and `chdir` for an image with this `config` object, and a
    /// spec that names nothing but `args`. [`plan`] works it out before the first call that needs root.
    fn planned(tag: &str, config: &str, args: Option<Vec<String>>) -> Planned {
        let dir = std::env::temp_dir().join(format!("melt-plan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ImageStore::open(dir.join("store")).unwrap();
        let etc = store.root().join("layers/l1/etc");
        fs::create_dir_all(&etc).unwrap();
        fs::write(
            etc.join("passwd"),
            "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1001:App:/home/app:/bin/sh\n",
        )
        .unwrap();
        fs::write(etc.join("group"), "root:x:0:\nstaff:x:50:app\n").unwrap();
        let digest = crate::Digest::of(tag.as_bytes());
        let image = ResolvedImage {
            digest: digest.clone(),
            manifest: digest.clone(),
            config_digest: digest,
            config: serde_json::from_str(&format!(
                r#"{{"architecture":"amd64","os":"linux","config":{config},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
            ))
            .unwrap(),
            layers: vec![],
        };
        let spec = LaunchSpec {
            id: tag.into(),
            hostname: tag.into(),
            image: &image,
            args,
            entrypoint: None,
            env: vec![],
            limits: Limits::default(),
            network: Network::Private,
            peers: vec![],
            read_only_root: true,
            user: None,
            mounts: vec![],
        };
        let p = plan(&store, &dir.join("c"), &["l1".to_string()], &spec, 1).unwrap();
        // The child reads the pointer arrays, so read those and not the strings they were made from.
        let strings = |ptrs: &[*const libc::c_char]| -> Vec<String> {
            let (end, ptrs) = ptrs.split_last().unwrap();
            assert!(end.is_null());
            ptrs.iter()
                // SAFETY: each pointer is into a C string that `p` owns.
                .map(|c| unsafe { CStr::from_ptr(*c) }.to_str().unwrap().to_string())
                .collect()
        };
        let out = Planned {
            argv: strings(&p.argv_ptrs),
            env: strings(&p.envp_ptrs),
            programs: p
                .candidates
                .iter()
                .map(|c| c.to_str().unwrap().into())
                .collect(),
            user: (p.uid, p.gid, p.groups.clone()),
            workdir: p.workdir.to_str().unwrap().into(),
        };
        fs::remove_dir_all(&dir).unwrap();
        out
    }

    #[derive(Debug, PartialEq)]
    struct Planned {
        argv: Vec<String>,
        env: Vec<String>,
        programs: Vec<String>,
        user: (u32, u32, Vec<libc::gid_t>),
        workdir: String,
    }

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_root_tier_takes_command_environment_user_and_directory_from_the_image() {
        assert_eq!(
            planned(
                "full",
                r#"{"User":"app","Env":["PATH=/opt/bin:/bin","A=1=2","EMPTY="],"Entrypoint":["serve","--x"],
                    "Cmd":["a b","c"],"WorkingDir":"/srv/work","Volumes":{"/data":{}}}"#,
                None
            ),
            Planned {
                argv: list(&["serve", "--x", "a b", "c"]),
                env: list(&["PATH=/opt/bin:/bin", "A=1=2", "EMPTY=", "HOME=/home/app"]),
                programs: list(&["/opt/bin/serve", "/bin/serve"]),
                user: (1000, 1001, vec![50]),
                workdir: "/srv/work".into(),
            }
        );
        // An image that sets none of them, as null, as absent, and with no config object at all.
        for (tag, config) in [
            (
                "null",
                r#"{"User":null,"Env":null,"Entrypoint":null,"Cmd":null,"WorkingDir":null}"#,
            ),
            ("empty", "{}"),
            ("none", "null"),
        ] {
            assert_eq!(
                planned(tag, config, Some(list(&["/bin/x"]))),
                Planned {
                    argv: list(&["/bin/x"]),
                    env: list(&[
                        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                        "HOME=/root"
                    ]),
                    programs: list(&["/bin/x"]),
                    user: (0, 0, vec![]),
                    workdir: "/".into(),
                },
                "{tag}"
            );
        }
    }
}
