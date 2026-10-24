//! Rootless mode: containers started by an ordinary user.
//!
//! The launch is the same as in root mode (see `launch.rs`) with a user namespace added. The parent process maps
//! the child's ids with `newuidmap` and `newgidmap` (the `uidmap` package), puts it in a cgroup below the user's
//! systemd-delegated subtree, and the child mounts overlayfs inside the user namespace. Anything the host user
//! cannot do to files owned by subordinate ids (unpack a layer with its recorded owners, delete a container's
//! upper directory, write a file as a container user) is done by a short-lived helper process that holds the
//! user namespace. See `docs/design/runtime.md`, "Host requirements" and "Privileges".
//!
//! Every host prerequisite is probed once into [`HostFacts`]. [`HostFacts::problems`] turns the facts into one
//! message per missing prerequisite, so each message has a unit test that needs no special host.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cgroup::CONTROLLERS;
use crate::sys::{self, WaitStatus};

/// The environment variable that names the one directory the rootless test binaries run from. An AppArmor profile
/// names a binary by path, and cargo's own test binary paths change with every build, so the tests are copied into
/// this directory first (`melt/scripts/test-rootless.sh`) and the profile names the directory.
pub const TEST_RUNTIME_BIN_ENV: &str = "MELT_TEST_RUNTIME_BIN";

/// Where the rootless test binaries live when `MELT_TEST_RUNTIME_BIN` is not set: `$HOME/tmp/melt-test-runtime-bin`.
pub fn test_runtime_bin() -> PathBuf {
    if let Some(p) = std::env::var_os(TEST_RUNTIME_BIN_ENV) {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("~"), PathBuf::from);
    home.join("tmp").join("melt-test-runtime-bin")
}

/// How much privilege the runtime uses to start containers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// An ordinary user. User namespace with subordinate id maps, a delegated cgroup subtree, overlayfs in the
    /// user namespace. The host network only.
    Rootless,
    /// The process is root. The launcher uses the host's namespaces directly. This is the explicit opt-in.
    Root,
}

impl Mode {
    /// Root mode when the process is root, rootless mode otherwise. Running the process as root is the opt-in.
    pub fn from_euid() -> Mode {
        if sys::geteuid() == 0 {
            Mode::Root
        } else {
            Mode::Rootless
        }
    }
}

/// How many ids the container sees: 0 is the host user, 1 to 65535 are the subordinate range.
pub(crate) const MAPPED_IDS: u32 = 65535;
/// A subordinate range must hold this many ids, the usual size that `usermod --add-subuids` grants.
pub(crate) const SUBID_NEEDED: u32 = 65536;
/// The first kernel that mounts overlayfs inside a user namespace.
const OVERLAY_USERNS_KERNEL: (u32, u32) = (5, 11);

/// The id maps of one rootless runtime: container id 0 is the host user, container ids 1 to 65535 are the
/// subordinate range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdMap {
    pub host_uid: u32,
    pub host_gid: u32,
    pub sub_uid: u32,
    pub sub_gid: u32,
}

impl IdMap {
    /// The arguments after the program name for `newuidmap` or `newgidmap`.
    pub(crate) fn args(&self, pid: i32, gid: bool) -> Vec<String> {
        let (host, sub) = if gid {
            (self.host_gid, self.sub_gid)
        } else {
            (self.host_uid, self.sub_uid)
        };
        vec![
            pid.to_string(),
            "0".into(),
            host.to_string(),
            "1".into(),
            "1".into(),
            sub.to_string(),
            MAPPED_IDS.to_string(),
        ]
    }
}

/// What a container launch may use: nothing special (root) or a user namespace (rootless).
#[derive(Clone, Debug)]
pub(crate) enum Access {
    Root,
    Rootless(IdMap),
}

impl Access {
    pub(crate) fn is_rootless(&self) -> bool {
        matches!(self, Access::Rootless(_))
    }

    /// Remove a tree. Rootless, files owned by subordinate ids refuse the host user, so the helper that holds the
    /// user namespace removes what is left.
    pub(crate) fn remove_tree(&self, p: &Path) -> io::Result<()> {
        match fs::remove_dir_all(p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => match self {
                Access::Rootless(map) if e.kind() == io::ErrorKind::PermissionDenied => {
                    run_in_userns(Enter::New(map), || match fs::remove_dir_all(p) {
                        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                        _ => Ok(()),
                    })
                }
                _ => Err(e),
            },
        }
    }
}

/// Which user namespace the helper process runs in.
pub(crate) enum Enter<'a> {
    /// A new one, mapped with `newuidmap` and `newgidmap`.
    New(&'a IdMap),
    /// The one open at this `/proc/<pid>/ns/user` descriptor, a container's.
    Existing(&'a File),
}

/// Run `f` in a forked helper process that holds a user namespace, and report whether it succeeded. Inside, the
/// helper has every capability over ids the namespace maps, so it can `chown` to a container id, write into a
/// container's overlay, or delete files the host user does not own.
///
/// The helper is a plain `fork` (glibc runs its fork handlers, so allocation is safe), single-threaded, and ends
/// with `_exit`, so `f` may allocate. A panic in `f` is caught and reported.
pub(crate) fn run_in_userns(
    enter: Enter<'_>,
    f: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let (ready_r, ready_w) = sys::pipe()?;
    let (go_r, go_w) = sys::pipe()?;
    let (res_r, res_w) = sys::pipe()?;
    // SAFETY: the child below makes only the calls this function lists and ends in _exit.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let outcome = (|| -> std::result::Result<(), String> {
                let entered = match &enter {
                    // SAFETY: unshare takes flags.
                    Enter::New(_) => unsafe { libc::unshare(libc::CLONE_NEWUSER) },
                    // SAFETY: setns takes a descriptor and a flag.
                    Enter::Existing(file) => unsafe {
                        libc::setns(file.as_raw_fd(), libc::CLONE_NEWUSER)
                    },
                };
                if entered < 0 {
                    return Err(format!(
                        "enter the user namespace: {}",
                        io::Error::last_os_error()
                    ));
                }
                sys::write_all(&ready_w, &[1]).map_err(|e| e.to_string())?;
                let mut go = [0u8; 1];
                if sys::read_full(&go_r, &mut go).map_err(|e| e.to_string())? != 1 {
                    return Err("the parent ended before the id maps were written".into());
                }
                f().map_err(|e| e.to_string())
            })();
            match outcome {
                Ok(()) => 0,
                Err(msg) => {
                    let _ = sys::write_all(&res_w, msg.as_bytes());
                    1
                }
            }
        }))
        .unwrap_or(2);
        // SAFETY: the child never returns into the parent's code.
        unsafe { libc::_exit(code) }
    }
    drop(ready_w);
    drop(go_r);
    drop(res_w);
    let mut ready = [0u8; 1];
    let up = sys::read_full(&ready_r, &mut ready)? == 1;
    let mut setup: std::result::Result<(), String> = Ok(());
    if up {
        if let Enter::New(map) = &enter {
            setup = apply_maps(pid, map);
        }
        if setup.is_ok() {
            sys::write_all(&go_w, &[1])?;
        } else {
            let _ = sys::kill(pid, libc::SIGKILL);
        }
    }
    let mut buf = vec![0u8; 8192];
    let n = sys::read_full(&res_r, &mut buf)?;
    let status = sys::waitpid(pid, true)?;
    if let Err(why) = setup {
        return Err(io::Error::other(why));
    }
    match status {
        Some(WaitStatus::Exited(0)) => Ok(()),
        other => {
            let msg = String::from_utf8_lossy(&buf[..n]).into_owned();
            Err(io::Error::other(if msg.is_empty() {
                format!("the user namespace helper ended with {other:?}")
            } else {
                msg
            }))
        }
    }
}

/// Write the uid and gid maps of the process `pid`, which holds a fresh user namespace, with the setuid helpers.
pub(crate) fn apply_maps(pid: i32, map: &IdMap) -> std::result::Result<(), String> {
    for (prog, gid) in [("newuidmap", false), ("newgidmap", true)] {
        let path = find_in_path(prog)
            .ok_or_else(|| format!("{prog} is not installed (install the uidmap package)"))?;
        let out = Command::new(&path)
            .args(map.args(pid, gid))
            .output()
            .map_err(|e| format!("run {}: {e}", path.display()))?;
        if !out.status.success() {
            return Err(format!(
                "{} refused the id map for pid {pid}: {}. Check the subordinate ranges in /etc/subuid and /etc/subgid.",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    Ok(())
}

fn find_in_path(prog: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    // The uidmap package installs to /usr/bin, and a stripped PATH should not hide it.
    for d in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        dirs.push(PathBuf::from(d));
    }
    dirs.into_iter().map(|d| d.join(prog)).find(|p| p.is_file())
}

/// A subordinate id range found for a user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubIds {
    /// No line names the user.
    None,
    /// The user has a line, but the largest range is this short.
    TooShort(u32),
    Range {
        start: u32,
        count: u32,
    },
}

/// Read `/etc/subuid` or `/etc/subgid` text (`name-or-uid:start:count` per line) for the user.
pub(crate) fn parse_subids(text: &str, user: Option<&str>, uid: u32) -> SubIds {
    let uid = uid.to_string();
    let mut best = SubIds::None;
    for line in text.lines() {
        let mut f = line.trim().split(':');
        let (Some(who), Some(start), Some(count)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if Some(who) != user && who != uid {
            continue;
        }
        let (Ok(start), Ok(count)) = (start.parse::<u32>(), count.parse::<u32>()) else {
            continue;
        };
        if count >= SUBID_NEEDED {
            return SubIds::Range { start, count };
        }
        best = match best {
            SubIds::TooShort(c) if c >= count => SubIds::TooShort(c),
            _ => SubIds::TooShort(count),
        };
    }
    best
}

/// What `unshare(CLONE_NEWUSER)` gave a probe process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsernsProbe {
    /// A user namespace with capabilities in it.
    Works,
    /// The namespace was made and holds no capabilities: a security module (AppArmor) took them away.
    NoCapabilities,
    /// The kernel refused to make the namespace.
    Refused(i32),
}

/// Everything the rootless launcher needs from the host, gathered once.
#[derive(Clone, Debug)]
pub(crate) struct HostFacts {
    pub euid: u32,
    pub egid: u32,
    pub user: Option<String>,
    pub newuidmap: bool,
    pub newgidmap: bool,
    pub subuid: SubIds,
    pub subgid: SubIds,
    pub userns: UsernsProbe,
    /// `kernel.apparmor_restrict_unprivileged_userns` is 1.
    pub apparmor_restricts: bool,
    /// The running executable, which the AppArmor profile must name.
    pub exe: PathBuf,
    pub kernel: Option<(u32, u32)>,
    pub overlay_listed: bool,
    /// The cgroup this user may use, or why there is none.
    pub cgroup: std::result::Result<PathBuf, String>,
}

impl HostFacts {
    pub(crate) fn probe() -> HostFacts {
        let euid = sys::geteuid();
        let user = user_name(euid);
        let read = |p: &str| fs::read_to_string(p).unwrap_or_default();
        HostFacts {
            euid,
            egid: sys::getegid(),
            subuid: parse_subids(&read("/etc/subuid"), user.as_deref(), euid),
            subgid: parse_subids(&read("/etc/subgid"), user.as_deref(), sys::getegid()),
            user,
            newuidmap: find_in_path("newuidmap").is_some(),
            newgidmap: find_in_path("newgidmap").is_some(),
            userns: probe_userns(),
            apparmor_restricts: read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .trim()
                == "1",
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("this executable")),
            kernel: parse_kernel(&read("/proc/sys/kernel/osrelease")),
            overlay_listed: read("/proc/filesystems")
                .lines()
                .any(|l| l.split_whitespace().last() == Some("overlay")),
            cgroup: own_cgroup_dir(Path::new("/sys/fs/cgroup"))
                .and_then(|own| delegated_base(Path::new("/sys/fs/cgroup"), &own)),
        }
    }

    /// One message per missing prerequisite. Empty means the host can run rootless containers.
    pub(crate) fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let who = self
            .user
            .clone()
            .unwrap_or_else(|| format!("uid {}", self.euid));
        for (name, present) in [("newuidmap", self.newuidmap), ("newgidmap", self.newgidmap)] {
            if !present {
                out.push(format!(
                    "{name} is not installed; install the uidmap package (apt install uidmap), which provides the setuid helpers that write a user namespace's id maps"
                ));
            }
        }
        for (file, found) in [("/etc/subuid", self.subuid), ("/etc/subgid", self.subgid)] {
            match found {
                SubIds::Range { .. } => {}
                SubIds::None => out.push(format!(
                    "{file} has no subordinate id range for {who}; add one of {SUBID_NEEDED} ids, for example `usermod --add-subuids 100000-165535 --add-subgids 100000-165535 {who}`"
                )),
                SubIds::TooShort(count) => out.push(format!(
                    "the subordinate id range for {who} in {file} holds {count} ids, and {SUBID_NEEDED} are needed so that every uid an image names is mapped"
                )),
            }
        }
        match self.userns {
            UsernsProbe::Works => {}
            UsernsProbe::NoCapabilities if self.apparmor_restricts => out.push(format!(
                "AppArmor restricts unprivileged user namespaces (kernel.apparmor_restrict_unprivileged_userns=1), so {} gets a user namespace with no capabilities; add an AppArmor profile that grants `userns,` to it. Run the tests from the one stable directory {} and name that directory in the profile (docs/design/runtime.md, Host requirements)",
                self.exe.display(),
                test_runtime_bin().display()
            )),
            UsernsProbe::NoCapabilities => out.push(format!(
                "a security module took every capability away inside a new user namespace for {}; allow user namespaces for this executable in its policy",
                self.exe.display()
            )),
            UsernsProbe::Refused(errno) => out.push(format!(
                "the kernel refused to create a user namespace ({}); check that user.max_user_namespaces is above zero and that unprivileged user namespaces are not disabled",
                io::Error::from_raw_os_error(errno)
            )),
        }
        match self.kernel {
            Some(k) if k < OVERLAY_USERNS_KERNEL => out.push(format!(
                "kernel {}.{} is older than {}.{}, the first to mount overlayfs inside a user namespace",
                k.0, k.1, OVERLAY_USERNS_KERNEL.0, OVERLAY_USERNS_KERNEL.1
            )),
            None => out.push(
                "the kernel version could not be read, so overlayfs inside a user namespace (5.11 or later) cannot be confirmed"
                    .into(),
            ),
            Some(_) => {}
        }
        if !self.overlay_listed {
            out.push(
                "overlayfs is not in /proc/filesystems; load the overlay kernel module (an ordinary user cannot)"
                    .into(),
            );
        }
        if let Err(why) = &self.cgroup {
            out.push(why.clone());
        }
        out
    }

    pub(crate) fn id_map(&self) -> Option<IdMap> {
        match (self.subuid, self.subgid) {
            (SubIds::Range { start: u, .. }, SubIds::Range { start: g, .. }) => Some(IdMap {
                host_uid: self.euid,
                host_gid: self.egid,
                sub_uid: u,
                sub_gid: g,
            }),
            _ => None,
        }
    }
}

/// `5.11` or later from an `osrelease` such as `6.8.0-146-generic`.
pub(crate) fn parse_kernel(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.trim().split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

fn user_name(uid: u32) -> Option<String> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: an all-zero passwd is a valid out value, and getpwuid_r fills it from `buf`.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: valid out pointers and a buffer with its length.
    let rc =
        unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r set pw_name to a NUL-terminated string inside `buf`.
    let name = unsafe { std::ffi::CStr::from_ptr(pw.pw_name) };
    name.to_str().ok().map(str::to_string)
}

/// Fork a probe process that makes a user namespace and reads its own capabilities. Under AppArmor's
/// restriction the namespace exists and holds none.
fn probe_userns() -> UsernsProbe {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    // SAFETY: the child makes only unshare, capget, and _exit, which are async-signal-safe.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return UsernsProbe::Refused(
            io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EAGAIN),
        );
    }
    if pid == 0 {
        // SAFETY: as above.
        unsafe {
            if libc::unshare(libc::CLONE_NEWUSER) < 0 {
                let errno = *libc::__errno_location();
                libc::_exit(100 + errno.min(150));
            }
            let header = Header {
                version: 0x2008_0522,
                pid: 0,
            };
            let mut data = [Data {
                effective: 0,
                permitted: 0,
                inheritable: 0,
            }; 2];
            if libc::syscall(libc::SYS_capget, &header, data.as_mut_ptr()) < 0 {
                libc::_exit(1);
            }
            libc::_exit(if data[0].effective | data[1].effective != 0 {
                0
            } else {
                1
            })
        }
    }
    match sys::waitpid(pid, true) {
        Ok(Some(WaitStatus::Exited(0))) => UsernsProbe::Works,
        Ok(Some(WaitStatus::Exited(1))) => UsernsProbe::NoCapabilities,
        Ok(Some(WaitStatus::Exited(c))) if c >= 100 => UsernsProbe::Refused(c - 100),
        _ => UsernsProbe::Refused(libc::EIO),
    }
}

/// The cgroup directory of this process: `/proc/self/cgroup`'s `0::<path>` under `mount`.
pub(crate) fn own_cgroup_dir(mount: &Path) -> std::result::Result<PathBuf, String> {
    let text = fs::read_to_string("/proc/self/cgroup")
        .map_err(|e| format!("cannot read /proc/self/cgroup ({e})"))?;
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| {
            format!(
                "this process is not in a cgroup v2 hierarchy; melt-runtime needs the unified hierarchy mounted at {}",
                mount.display()
            )
        })?;
    Ok(mount.join(path.trim().trim_start_matches('/')))
}

fn writable(p: &Path) -> bool {
    crate::sys::cstr(p)
        // SAFETY: a valid C string and a mode.
        .map(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0)
        .unwrap_or(false)
}

/// The nearest cgroup at or above `own` (never `mount` itself) that this user may create cgroups in, and that
/// holds the `memory`, `pids`, and `cpu` controllers for its children: they are in its `cgroup.subtree_control`,
/// or it holds no process, so they can be enabled. On a systemd host that is `user@<uid>.service` or a unit started
/// with `Delegate=yes`.
pub(crate) fn delegated_base(mount: &Path, own: &Path) -> std::result::Result<PathBuf, String> {
    if !mount.join("cgroup.controllers").is_file() {
        return Err(format!(
            "cgroup v2 is not mounted at {}; melt-runtime needs the unified hierarchy",
            mount.display()
        ));
    }
    let words = |p: PathBuf| fs::read_to_string(p).unwrap_or_default();
    let mut lacking: Option<String> = None;
    let mut dir = own.to_path_buf();
    while dir != mount && dir.starts_with(mount) {
        if writable(&dir) && writable(&dir.join("cgroup.subtree_control")) {
            let enabled = words(dir.join("cgroup.subtree_control"));
            let available = words(dir.join("cgroup.controllers"));
            let empty = words(dir.join("cgroup.procs")).trim().is_empty();
            let missing: Vec<&str> = CONTROLLERS
                .iter()
                .copied()
                .filter(|c| {
                    let on = enabled.split_whitespace().any(|x| x == *c);
                    let can = empty && available.split_whitespace().any(|x| x == *c);
                    !on && !can
                })
                .collect();
            if missing.is_empty() {
                return Ok(dir);
            }
            lacking.get_or_insert_with(|| {
                format!(
                    "cgroup delegation is incomplete: {} is yours but the {} controller(s) are not delegated to it or hold processes; have systemd delegate them (Delegate=cpu memory pids on user@{}.service) or start under `systemd-run --user --scope -p Delegate=yes`",
                    dir.display(),
                    missing.join(", "),
                    sys::geteuid()
                )
            });
        }
        if !dir.pop() {
            break;
        }
    }
    Err(lacking.unwrap_or_else(|| {
        format!(
            "no cgroup at or above {} is writable by uid {}; systemd must delegate a cgroup subtree to the user (user@{}.service does by default), or start under `systemd-run --user --scope -p Delegate=yes`",
            own.display(),
            sys::geteuid(),
            sys::geteuid()
        )
    }))
}

/// Where a rootless runtime puts its cgroups. A relative path goes under `base`. An absolute path under `base`
/// stays. Any other absolute path (for example the `/sys/fs/cgroup/...` a root-mode caller names) keeps only its
/// last part, below `base`.
pub(crate) fn rootless_cgroup_root(configured: &Path, base: &Path) -> PathBuf {
    if configured.is_relative() {
        return base.join(configured);
    }
    if configured.starts_with(base) && configured != base {
        return configured.to_path_buf();
    }
    base.join(configured.file_name().unwrap_or_default())
}

/// The cgroup this user may use as a base, for callers that make their own cgroups below it.
pub fn delegated_cgroup_base() -> std::result::Result<PathBuf, String> {
    let mount = Path::new("/sys/fs/cgroup");
    own_cgroup_dir(mount).and_then(|own| delegated_base(mount, &own))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> HostFacts {
        HostFacts {
            euid: 1003,
            egid: 1003,
            user: Some("lucas".into()),
            newuidmap: true,
            newgidmap: true,
            subuid: SubIds::Range {
                start: 100000,
                count: 65536,
            },
            subgid: SubIds::Range {
                start: 100000,
                count: 65536,
            },
            userns: UsernsProbe::Works,
            apparmor_restricts: true,
            exe: PathBuf::from("/x/melt-test-runtime-bin/launcher"),
            kernel: Some((6, 8)),
            overlay_listed: true,
            cgroup: Ok(PathBuf::from("/sys/fs/cgroup/user.slice/u")),
        }
    }

    fn only(f: HostFacts, needle: &str) {
        let p = f.problems();
        assert_eq!(p.len(), 1, "exactly one problem: {p:?}");
        assert!(p[0].contains(needle), "{needle:?} in {:?}", p[0]);
    }

    #[test]
    fn a_complete_host_has_no_problem() {
        assert!(good().problems().is_empty());
        assert!(good().id_map().is_some());
    }

    #[test]
    fn missing_newuidmap_is_named() {
        let mut f = good();
        f.newuidmap = false;
        only(f, "newuidmap is not installed; install the uidmap package");
    }

    #[test]
    fn missing_newgidmap_is_named() {
        let mut f = good();
        f.newgidmap = false;
        only(f, "newgidmap is not installed; install the uidmap package");
    }

    #[test]
    fn missing_subuid_range_is_named() {
        let mut f = good();
        f.subuid = SubIds::None;
        assert!(f.id_map().is_none());
        only(f, "/etc/subuid has no subordinate id range for lucas");
    }

    #[test]
    fn missing_subgid_range_is_named() {
        let mut f = good();
        f.subgid = SubIds::None;
        only(f, "/etc/subgid has no subordinate id range for lucas");
    }

    #[test]
    fn a_short_subuid_range_is_named() {
        let mut f = good();
        f.subuid = SubIds::TooShort(1000);
        only(f, "in /etc/subuid holds 1000 ids");
    }

    #[test]
    fn the_apparmor_userns_restriction_is_named_with_the_stable_path() {
        let mut f = good();
        f.userns = UsernsProbe::NoCapabilities;
        let p = f.problems();
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("AppArmor restricts unprivileged user namespaces"));
        assert!(p[0].contains("kernel.apparmor_restrict_unprivileged_userns=1"));
        assert!(p[0].contains("/x/melt-test-runtime-bin/launcher"));
        assert!(p[0].contains(&test_runtime_bin().display().to_string()));
        assert!(p[0].contains("`userns,`"));
    }

    #[test]
    fn a_capability_less_namespace_without_apparmor_names_a_security_module() {
        let mut f = good();
        f.userns = UsernsProbe::NoCapabilities;
        f.apparmor_restricts = false;
        only(f, "a security module took every capability away");
    }

    #[test]
    fn a_refused_user_namespace_is_named() {
        let mut f = good();
        f.userns = UsernsProbe::Refused(libc::ENOSPC);
        only(f, "the kernel refused to create a user namespace");
    }

    #[test]
    fn an_old_kernel_is_named() {
        let mut f = good();
        f.kernel = Some((5, 4));
        only(f, "kernel 5.4 is older than 5.11");
    }

    #[test]
    fn an_unreadable_kernel_version_is_named() {
        let mut f = good();
        f.kernel = None;
        only(f, "kernel version could not be read");
    }

    #[test]
    fn a_missing_overlay_module_is_named() {
        let mut f = good();
        f.overlay_listed = false;
        only(f, "overlayfs is not in /proc/filesystems");
    }

    #[test]
    fn missing_cgroup_delegation_is_named() {
        let mut f = good();
        f.cgroup = Err("cgroup delegation is incomplete: x".into());
        only(f, "cgroup delegation is incomplete");
    }

    #[test]
    fn every_missing_prerequisite_is_reported_together() {
        let mut f = good();
        f.newuidmap = false;
        f.newgidmap = false;
        f.subuid = SubIds::None;
        f.subgid = SubIds::None;
        f.userns = UsernsProbe::NoCapabilities;
        f.kernel = Some((5, 4));
        f.overlay_listed = false;
        f.cgroup = Err("cgroup delegation is incomplete".into());
        assert_eq!(f.problems().len(), 8);
    }

    #[test]
    fn subordinate_ranges_parse_by_name_or_uid() {
        let text = "root:100000:65536\nlucas:200000:65536\n1003:300000:10\nbob:400000:65536\n";
        assert_eq!(
            parse_subids(text, Some("lucas"), 1003),
            SubIds::Range {
                start: 200000,
                count: 65536
            }
        );
        assert_eq!(
            parse_subids(text, Some("carol"), 1003),
            SubIds::TooShort(10)
        );
        assert_eq!(parse_subids(text, Some("carol"), 5), SubIds::None);
        assert_eq!(
            parse_subids("junk\n::\nlucas:x:y\n", Some("lucas"), 1003),
            SubIds::None
        );
    }

    #[test]
    fn kernel_releases_parse() {
        assert_eq!(parse_kernel("6.8.0-146-generic\n"), Some((6, 8)));
        assert_eq!(parse_kernel("5.11.0"), Some((5, 11)));
        assert_eq!(parse_kernel("garbage"), None);
    }

    #[test]
    fn the_id_map_arguments_map_root_to_the_user_and_the_rest_to_the_range() {
        let m = IdMap {
            host_uid: 1003,
            host_gid: 1004,
            sub_uid: 100000,
            sub_gid: 200000,
        };
        assert_eq!(
            m.args(77, false),
            ["77", "0", "1003", "1", "1", "100000", "65535"]
        );
        assert_eq!(
            m.args(77, true),
            ["77", "0", "1004", "1", "1", "200000", "65535"]
        );
    }

    #[test]
    fn the_cgroup_root_stays_below_the_delegated_base() {
        let base = Path::new("/sys/fs/cgroup/user.slice/u");
        assert_eq!(
            rootless_cgroup_root(Path::new("melt"), base),
            base.join("melt")
        );
        assert_eq!(
            rootless_cgroup_root(Path::new("/sys/fs/cgroup/melt-test-runtime"), base),
            base.join("melt-test-runtime")
        );
        assert_eq!(
            rootless_cgroup_root(&base.join("deep/er"), base),
            base.join("deep/er")
        );
    }

    /// A fake cgroup tree: `mount/` with `cgroup.controllers`, and the named directories below it.
    fn tree(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("melt-rootless-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        p
    }

    fn cg(dir: &Path, controllers: &str, enabled: &str, procs: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("cgroup.controllers"), controllers).unwrap();
        fs::write(dir.join("cgroup.subtree_control"), enabled).unwrap();
        fs::write(dir.join("cgroup.procs"), procs).unwrap();
    }

    #[test]
    fn the_delegated_base_skips_a_scope_that_holds_processes() {
        let m = tree("scope");
        let svc = m.join("user.slice/user@1.service");
        let scope = svc.join("a.scope");
        cg(&svc, "cpu memory pids\n", "cpu memory pids\n", "");
        cg(&scope, "cpu memory pids\n", "", "42\n");
        assert_eq!(delegated_base(&m, &scope).unwrap(), svc);
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn the_delegated_base_accepts_an_empty_cgroup_that_can_enable_the_controllers() {
        let m = tree("empty");
        let svc = m.join("s");
        cg(&svc, "cpu memory pids\n", "", "");
        assert_eq!(delegated_base(&m, &svc).unwrap(), svc);
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn a_cgroup_without_the_controllers_is_named() {
        let m = tree("lacking");
        let svc = m.join("s");
        cg(&svc, "cpu\n", "", "9\n");
        let why = delegated_base(&m, &svc).unwrap_err();
        assert!(why.contains("cgroup delegation is incomplete"), "{why}");
        assert!(why.contains("memory"), "{why}");
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn no_cgroup_v2_is_named() {
        let m = std::env::temp_dir().join(format!("melt-rootless-nov2-{}", std::process::id()));
        fs::create_dir_all(&m).unwrap();
        let why = delegated_base(&m, &m.join("x")).unwrap_err();
        assert!(why.contains("cgroup v2 is not mounted"), "{why}");
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn an_unwritable_tree_is_named() {
        // Only meaningful for an ordinary user: root can write anywhere.
        if sys::geteuid() == 0 {
            return;
        }
        let m = tree("ro");
        let svc = m.join("s");
        cg(&svc, "cpu memory pids\n", "cpu memory pids\n", "");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&svc, fs::Permissions::from_mode(0o555)).unwrap();
        let why = delegated_base(&m, &svc).unwrap_err();
        assert!(why.contains("is writable by uid"), "{why}");
        fs::set_permissions(&svc, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn the_helper_reports_a_failed_entry_instead_of_hanging() {
        // A descriptor that is not a user namespace is refused by setns inside the helper, and the parent sees the
        // reason rather than a hang.
        let f = File::open("/proc/self/status").unwrap();
        let err = run_in_userns(Enter::Existing(&f), || Ok(())).unwrap_err();
        assert!(
            err.to_string().contains("enter the user namespace"),
            "{err}"
        );
    }
}
