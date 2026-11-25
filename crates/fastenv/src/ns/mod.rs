// ns/mod.rs — the fastenv-ns launcher: namespaces, mounts, and the job exec.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md sections 3 and 7
//   - crates/fastenv/docs/prd.md section 0.1 (RL-1, RL-2, RL-3)
//
// fastenv-ns is the one process the fastenv host grant lets create a useful
// user namespace. It is a static binary at a root-owned path
// (`grant::GRANT_PATH`), not setuid. Its main is `src/bin/fastenv-ns.rs`;
// everything it does is here, so `fastenv probe` runs the same checks.
//
// Setup, in order (`run`):
//   1. Refuse a dynamic build, uid 0, or a dead parent. Set PDEATHSIG.
//   2. Join the run cgroup fastenv made under the delegated subtree, if any.
//   3. Refuse if a ptrace tracer is attached. unshare(CLONE_NEWUSER). Open
//      uid_map, setgroups, gid_map, then set PR_SET_DUMPABLE 0, refuse
//      again if a tracer attached meanwhile (TracerPid in
//      /proc/self/status), then map the invoking uid and gid one to one.
//   4. unshare mount, PID, network, IPC, and UTS namespaces.
//   5. fork. The child is PID 1 of the new PID namespace. It mounts the
//      fork's overlayfs at the fork root (or binds a plain root), binds the
//      declared mounts, mounts /proc, a minimal /dev, and a tmpfs
//      /tmp, pivots into the root, remounts it read-only, sets the hostname,
//      and brings loopback up.
//   6. With `--relay`, PID 1 forks the relay agent first, inside the job's
//      own network namespace, and then closes every relay descriptor itself,
//      so only the agent holds one. The agent is `relay::agent::run`: it
//      listens on the declared loopback ports inside the job and carries bytes
//      over the setup-time socketpairs the daemon made. It never learns a host
//      destination (`relay.rs`). For a `datagram` endpoint it binds the
//      declared loopback UDP port and carries one flow's packets
//      (`relay_datagram.rs`, the `relay-datagram` feature). For a
//      `datagram_ingress` endpoint it sends each flow to the declared job UDP
//      port from a socket of its own (`relay-datagram-ingress`). The workload holds
//      no relay descriptor either: step 7's `close_range` closes every one of
//      them before execve.
//   7. PID 1 forks the job. The job sets no_new_privs, drops every
//      capability (bounding, ambient, effective, permitted, inheritable),
//      installs the Landlock ruleset and the seccomp filter, and execs.
//      With `--barrier` the job first holds at the prepare barrier: it
//      writes "prepared" on the status fd and reads one byte from
//      BARRIER_FD. Only BARRIER_RELEASE lets it exec. EOF (the daemon
//      closed or died) or any other byte ends it, and no image code runs
//      (runtime-architecture chapter 7, the trusted static entry barrier).
//      The job's pid does not change across the exec.
//   8. PID 1 drops its own capabilities and reaps until the job exits, then
//      exits with the job's code. The kernel kills every process left in the
//      PID namespace (I-2, no orphan survives).
//
// Step 3 maps one identity: the invoking uid and gid one to one, or, with
// `--map-user UID:GID`, that non-zero image identity to the invoking one.
// A zero image uid or gid is refused at parse and again before the user
// namespace exists, so no job can hold root inside it
// (launcher::mapping, runtime-architecture chapter 3).
//
// A setup failure is written to the status fd (3) as "<step-id> <errno>" and
// fastenv-ns exits 125. The job never runs after a failed step.

pub mod i5_run;
pub mod landlock;
pub mod nest;
pub mod seccomp;
pub mod subid;

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// The exit code fastenv-ns uses when setup fails before the job runs.
pub const SETUP_FAILED: i32 = 125;

/// The fd fastenv hands fastenv-ns for setup status.
pub const STATUS_FD: i32 = 3;

/// The fd fastenv hands fastenv-ns for the prepare barrier, with `--barrier`.
/// It is the read end of a pipe whose only write end the daemon holds.
pub const BARRIER_FD: i32 = 4;

/// The fd a nesting-enabled scope's spawner reads orders from. It is the scope end of a socket pair
/// whose other end only the host holds (`ns::nest::wire`). The payload never has it.
pub const ORDER_FD: i32 = 5;

/// The one byte that releases a job held at the barrier. Anything else, or
/// EOF, ends the job before it runs any image code.
pub const BARRIER_RELEASE: u8 = b'A';

/// The byte that releases a held job and hands it environment variables to exec with
/// (`ccsd-env-delivery-opt-in`, runtime-architecture chapter 7, "Environment delivery, the
/// lower-security opt-in"). It is followed by a 4-byte big-endian length, at most
/// [`RELEASE_ENV_MAX`], then that many bytes: `NAME=VALUE` entries, each ending in a NUL. The
/// variables exist only from the release on: nothing before the barrier holds them, and the held
/// process reads them only after the daemon verified and consumed the activation receipt.
pub const BARRIER_RELEASE_ENV: u8 = b'E';

/// Longest environment block a release may carry, in bytes.
pub const RELEASE_ENV_MAX: usize = 16 * 1024;

/// Most environment pointers a released job execs with: its own environment plus the released
/// entries. A job whose environment would exceed it is not released.
pub const RELEASE_ENV_MAX_PTRS: usize = 1024;

/// The line a held job writes on the status fd once its sandbox is installed.
pub const PREPARED_LINE: &str = "prepared";

/// What `fastenv-ns features` prints: the launcher protocol this build speaks.
/// A launcher installed before the barrier prints its usage instead.
pub const FEATURES: &str =
    "barrier map-user nest-scope nest-narrow relay pinned-root relay-datagram release-env relay-probe-reuse relay-datagram-ingress";

/// The last errno of the calling thread.
pub fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The symbolic name of an errno, as the refusal text prints it.
pub fn errno_name(e: i32) -> String {
    let name = match e {
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::ESRCH => "ESRCH",
        libc::EINTR => "EINTR",
        libc::EIO => "EIO",
        libc::E2BIG => "E2BIG",
        libc::EBADF => "EBADF",
        libc::ECHILD => "ECHILD",
        libc::EAGAIN => "EAGAIN",
        libc::ENOMEM => "ENOMEM",
        libc::EACCES => "EACCES",
        libc::EFAULT => "EFAULT",
        libc::EBUSY => "EBUSY",
        libc::EEXIST => "EEXIST",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::EINVAL => "EINVAL",
        libc::ENOSPC => "ENOSPC",
        libc::EROFS => "EROFS",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::ENOSYS => "ENOSYS",
        libc::ELOOP => "ELOOP",
        libc::EUSERS => "EUSERS",
        libc::EOPNOTSUPP => "EOPNOTSUPP",
        libc::ECANCELED => "ECANCELED",
        libc::EPROTO => "EPROTO",
        _ => return format!("errno {e}"),
    };
    name.to_owned()
}

/// A setup step. Its id travels on the status fd, its name in the refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Step {
    NotStatic = 1,
    RootUid,
    ParentGone,
    CgroupJoin,
    UserNamespace,
    UidMapWrite,
    SetgroupsWrite,
    GidMapWrite,
    Dumpable,
    MountNamespace,
    MountPropagation,
    Namespaces,
    Fork,
    BindMount,
    ProcMount,
    DevMount,
    TmpMount,
    PivotRoot,
    RootReadOnly,
    Hostname,
    Loopback,
    Chdir,
    NoNewPrivs,
    Capabilities,
    LandlockAbi,
    LandlockRuleset,
    LandlockRulePath,
    LandlockAddRule,
    LandlockRestrict,
    Seccomp,
    Execve,
    ProbeChild,
    OverlayMount,
    Barrier,
    Traced,
    NestSpawner,
    RelayAgent,
    RelayFd,
}

const ALL_STEPS: &[Step] = &[
    Step::NotStatic,
    Step::RootUid,
    Step::ParentGone,
    Step::CgroupJoin,
    Step::UserNamespace,
    Step::UidMapWrite,
    Step::SetgroupsWrite,
    Step::GidMapWrite,
    Step::Dumpable,
    Step::MountNamespace,
    Step::MountPropagation,
    Step::Namespaces,
    Step::Fork,
    Step::BindMount,
    Step::ProcMount,
    Step::DevMount,
    Step::TmpMount,
    Step::PivotRoot,
    Step::RootReadOnly,
    Step::Hostname,
    Step::Loopback,
    Step::Chdir,
    Step::NoNewPrivs,
    Step::Capabilities,
    Step::LandlockAbi,
    Step::LandlockRuleset,
    Step::LandlockRulePath,
    Step::LandlockAddRule,
    Step::LandlockRestrict,
    Step::Seccomp,
    Step::Execve,
    Step::ProbeChild,
    Step::OverlayMount,
    Step::Barrier,
    Step::Traced,
    Step::NestSpawner,
    Step::RelayAgent,
    Step::RelayFd,
];

impl Step {
    pub fn name(self) -> &'static str {
        match self {
            Step::NotStatic => "fastenv-ns static build",
            Step::RootUid => "non-root uid",
            Step::ParentGone => "parent process",
            Step::CgroupJoin => "cgroup join",
            Step::UserNamespace => "user namespace",
            Step::UidMapWrite => "uid_map write",
            Step::SetgroupsWrite => "setgroups write",
            Step::GidMapWrite => "gid_map write",
            Step::Dumpable => "PR_SET_DUMPABLE",
            Step::MountNamespace => "mount namespace",
            Step::MountPropagation => "mount propagation",
            Step::Namespaces => "pid, network, ipc and uts namespaces",
            Step::Fork => "fork",
            Step::BindMount => "bind mount",
            Step::ProcMount => "proc mount",
            Step::DevMount => "dev mount",
            Step::TmpMount => "tmp mount",
            Step::PivotRoot => "pivot_root",
            Step::RootReadOnly => "read-only root",
            Step::Hostname => "hostname",
            Step::Loopback => "loopback",
            Step::Chdir => "working directory",
            Step::NoNewPrivs => "no_new_privs",
            Step::Capabilities => "capability drop",
            Step::LandlockAbi => "landlock abi",
            Step::LandlockRuleset => "landlock ruleset",
            Step::LandlockRulePath => "landlock rule path",
            Step::LandlockAddRule => "landlock add rule",
            Step::LandlockRestrict => "landlock restrict",
            Step::Seccomp => "seccomp filter",
            Step::Execve => "job execve",
            Step::ProbeChild => "probe child",
            Step::OverlayMount => "overlay mount",
            Step::Barrier => "prepare barrier",
            Step::Traced => "no ptrace tracer",
            Step::NestSpawner => "nested scope spawner",
            Step::RelayAgent => "relay agent",
            Step::RelayFd => "relay descriptor",
        }
    }

    pub fn from_id(id: u8) -> Option<Step> {
        ALL_STEPS.iter().copied().find(|s| *s as u8 == id)
    }

    /// The steps only the fastenv host grant makes pass. A failure here is a
    /// missing grant, refused with exit 3.
    pub fn needs_grant(self) -> bool {
        matches!(
            self,
            Step::UserNamespace
                | Step::UidMapWrite
                | Step::SetgroupsWrite
                | Step::GidMapWrite
                | Step::MountNamespace
                | Step::MountPropagation
                | Step::Namespaces
        )
    }

    /// The hygiene layers a job's contract claims. A failure here is a
    /// refusal by name, never a run without the layer (N-6).
    pub fn is_layer(self) -> bool {
        matches!(
            self,
            Step::NoNewPrivs
                | Step::LandlockAbi
                | Step::LandlockRuleset
                | Step::LandlockRulePath
                | Step::LandlockAddRule
                | Step::LandlockRestrict
                | Step::Seccomp
        )
    }
}

/// A failed step and the errno it saw.
pub type Failure = (Step, i32);

fn check(rc: libc::c_long, step: Step) -> Result<(), Failure> {
    if rc < 0 {
        Err((step, errno()))
    } else {
        Ok(())
    }
}

fn cstr(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).expect("path holds no NUL byte")
}

// ---------------------------------------------------------------------------
// Probe checks (shared by `fastenv probe` and `fastenv-ns probe`)
// ---------------------------------------------------------------------------

/// Run `f` in a forked child and return its result. The child must only make
/// syscalls on memory prepared before the fork, because the caller may be
/// multi-threaded.
pub fn in_child(f: impl FnOnce() -> Result<(), Failure>) -> Result<(), Failure> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int buffer.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err((Step::ProbeChild, errno()));
    }
    // SAFETY: the child only runs `f` (syscalls on prepared memory), writes
    // the result to the pipe, and calls _exit.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let e = errno();
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err((Step::ProbeChild, e));
    }
    if pid == 0 {
        unsafe { libc::close(fds[0]) };
        let mut msg = [0u8; 5];
        let code = match f() {
            Ok(()) => 0,
            Err((step, e)) => {
                msg[0] = step as u8;
                msg[1..].copy_from_slice(&(e as u32).to_le_bytes());
                1
            }
        };
        unsafe {
            libc::write(fds[1], msg.as_ptr().cast(), msg.len());
            libc::_exit(code);
        }
    }
    unsafe { libc::close(fds[1]) };
    let mut msg = [0u8; 5];
    let mut got = 0usize;
    while got < msg.len() {
        // SAFETY: reading into the remaining part of msg.
        let n = unsafe { libc::read(fds[0], msg[got..].as_mut_ptr().cast(), msg.len() - got) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    unsafe { libc::close(fds[0]) };
    let status = wait_for(pid);
    if got != msg.len() {
        return Err((Step::ProbeChild, status_errno(status)));
    }
    if msg[0] == 0 {
        return Ok(());
    }
    let step = Step::from_id(msg[0]).unwrap_or(Step::ProbeChild);
    let e = u32::from_le_bytes([msg[1], msg[2], msg[3], msg[4]]) as i32;
    Err((step, e))
}

fn status_errno(status: i32) -> i32 {
    if libc::WIFSIGNALED(status) {
        libc::EINTR
    } else {
        libc::ECHILD
    }
}

/// Wait for `pid`, retrying on EINTR. Returns the raw wait status.
pub fn wait_for(pid: libc::pid_t) -> i32 {
    let mut status = 0;
    loop {
        // SAFETY: status is a valid int.
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc == pid {
            return status;
        }
        if rc < 0 && errno() != libc::EINTR {
            return status;
        }
    }
}

/// Map a wait status to a shell-style exit code.
pub fn exit_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

/// The id map lines for the invoking uid and gid, one to one.
struct IdMaps {
    uid_line: Vec<u8>,
    gid_line: Vec<u8>,
}

impl IdMaps {
    fn current() -> IdMaps {
        IdMaps::for_user(None)
    }

    /// One line per map: `image` (or the invoking id) inside, the invoking
    /// id outside, a range of one. The invoking process may write exactly
    /// this without a setuid helper or a subordinate range (RL-6).
    fn for_user(image: Option<(u32, u32)>) -> IdMaps {
        // SAFETY: getuid and getgid cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let (inner_uid, inner_gid) = image.unwrap_or((uid, gid));
        IdMaps {
            uid_line: format!("{inner_uid} {uid} 1\n").into_bytes(),
            gid_line: format!("{inner_gid} {gid} 1\n").into_bytes(),
        }
    }
}

fn open_wo(path: &CStr, step: Step) -> Result<i32, Failure> {
    // SAFETY: path is NUL-terminated.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        Err((step, errno()))
    } else {
        Ok(fd)
    }
}

fn write_all(fd: i32, bytes: &[u8], step: Step) -> Result<(), Failure> {
    // SAFETY: bytes is a valid buffer.
    let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    if n == bytes.len() as isize {
        Ok(())
    } else if n < 0 {
        Err((step, errno()))
    } else {
        Err((step, libc::EIO))
    }
}

/// The TracerPid field of a /proc/<pid>/status text: the pid of the
/// process tracing it, 0 when none. None when the field is missing or
/// malformed.
fn tracer_pid(status: &[u8]) -> Option<i32> {
    const FIELD: &[u8] = b"TracerPid:";
    let at = status.windows(FIELD.len()).position(|w| w == FIELD)?;
    if at != 0 && status[at - 1] != b'\n' {
        return None;
    }
    let mut rest = &status[at + FIELD.len()..];
    while let [b' ' | b'\t', tail @ ..] = rest {
        rest = tail;
    }
    let mut pid: i32 = 0;
    let mut digits = 0;
    for &b in rest {
        match b {
            b'0'..=b'9' => {
                pid = pid.checked_mul(10)?.checked_add(i32::from(b - b'0'))?;
                digits += 1;
            }
            b'\n' => break,
            _ => return None,
        }
    }
    (digits > 0).then_some(pid)
}

/// Refuse, by step `Traced` with EPERM, when a ptrace tracer is attached to
/// this process: TracerPid in /proc/self/status is not 0. An unreadable or
/// malformed status is refused too, never read as "not traced".
///
/// This is hygiene next to Yama and PR_SET_DUMPABLE 0, not a boundary: a
/// tracer that is already attached can rewrite this read (G-6). It uses
/// only syscalls on a stack buffer, so it is safe in a forked child.
pub fn refuse_if_traced() -> Result<(), Failure> {
    // SAFETY: the path is NUL-terminated.
    let fd = unsafe {
        libc::open(
            c"/proc/self/status".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err((Step::Traced, errno()));
    }
    let mut buf = [0u8; 4096];
    let mut len = 0;
    let mut read_errno = 0;
    while len < buf.len() {
        // SAFETY: the destination is the unread tail of buf.
        let n = unsafe { libc::read(fd, buf[len..].as_mut_ptr().cast(), buf.len() - len) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            read_errno = errno();
            break;
        }
        if n == 0 {
            break;
        }
        len += n as usize;
    }
    // SAFETY: fd was opened above.
    unsafe { libc::close(fd) };
    if read_errno != 0 {
        return Err((Step::Traced, read_errno));
    }
    match tracer_pid(&buf[..len]) {
        Some(0) => Ok(()),
        Some(_) => Err((Step::Traced, libc::EPERM)),
        None => Err((Step::Traced, libc::EPROTO)),
    }
}

/// Become non-dumpable, then write the id maps through the fds a caller
/// opened while it still was dumpable.
///
/// The second tracer refusal sits here, between PR_SET_DUMPABLE 0 and the
/// uid_map write: the launcher is about to hold the new namespace's
/// capabilities, and a tracer that attached during the unshare or the opens
/// was not there for the first check. Removing the refusal from here is
/// caught by name by `the_tracer_refusal_guards_the_uid_map_write`.
///
/// The uid_map write comes first; an earlier failure to open setgroups or
/// gid_map is reported only after it, so a host without the grant is named by
/// its uid_map write (H-2).
fn write_id_maps_undumpable(
    maps: &IdMaps,
    uid_fd: i32,
    setgroups_fd: Result<i32, Failure>,
    gid_fd: Result<i32, Failure>,
) -> Result<(), Failure> {
    // SAFETY: prctl with integer arguments.
    check(
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } as libc::c_long,
        Step::Dumpable,
    )
    .and_then(|()| refuse_if_traced())
    .and_then(|()| write_all(uid_fd, &maps.uid_line, Step::UidMapWrite))
    .and_then(|()| write_all(setgroups_fd?, b"deny", Step::SetgroupsWrite))
    .and_then(|()| write_all(gid_fd?, &maps.gid_line, Step::GidMapWrite))
}

/// Enter a new user namespace and map the invoking uid and gid one to one.
///
/// The map files are opened before PR_SET_DUMPABLE 0, because a
/// non-dumpable process's /proc files belong to root and the open would
/// fail. They are written after it. So from exec until PR_SET_DUMPABLE 0 the
/// launcher is dumpable, and an ancestor of it may attach (Yama scope 1
/// permits that, and the AppArmor `tracedby` deny does not bind an
/// unconfined tracer). G-6 claims only that no job payload and no process
/// that is not an ancestor can attach. As hygiene, setup refuses by name
/// (step `Traced`) if a tracer is attached before the unshare, or after
/// PR_SET_DUMPABLE 0 and before the uid_map write
/// (`write_id_maps_undumpable`).
fn enter_user_namespace(maps: &IdMaps) -> Result<(), Failure> {
    refuse_if_traced()?;
    // SAFETY: unshare takes a flag word.
    check(
        unsafe { libc::unshare(libc::CLONE_NEWUSER) } as libc::c_long,
        Step::UserNamespace,
    )?;
    let uid_fd = open_wo(c"/proc/self/uid_map", Step::UidMapWrite)?;
    let setgroups_fd = open_wo(c"/proc/self/setgroups", Step::SetgroupsWrite);
    let gid_fd = open_wo(c"/proc/self/gid_map", Step::GidMapWrite);
    let result = write_id_maps_undumpable(maps, uid_fd, setgroups_fd, gid_fd);
    for fd in [Ok(uid_fd), setgroups_fd, gid_fd].into_iter().flatten() {
        // SAFETY: fd was opened above.
        unsafe { libc::close(fd) };
    }
    result
}

fn make_mount_private() -> Result<(), Failure> {
    // SAFETY: a propagation change on "/" with no source or data.
    check(
        unsafe {
            libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        } as libc::c_long,
        Step::MountPropagation,
    )
}

/// The grant check: a user namespace with a written uid_map, and a mount
/// namespace in it whose propagation can be changed. Runs in a child, so the
/// caller stays in the host namespaces.
pub fn grant_check() -> Result<(), Failure> {
    let maps = IdMaps::current();
    in_child(move || {
        enter_user_namespace(&maps)?;
        // SAFETY: unshare takes a flag word.
        check(
            unsafe { libc::unshare(libc::CLONE_NEWNS) } as libc::c_long,
            Step::MountNamespace,
        )?;
        make_mount_private()
    })
}

/// The layer check: no_new_privs, the Landlock ruleset, and the seccomp
/// filter a job gets, installed in a child (defeat run 9).
pub fn layer_check() -> Result<(), Failure> {
    let ruleset = landlock::Ruleset {
        rules: vec![landlock::Rule {
            path: CString::new("/").unwrap(),
            access: landlock::READ_EXEC,
            is_file: false,
        }],
    };
    let filter = seccomp::job_filter();
    in_child(move || {
        set_no_new_privs()?;
        ruleset.install()?;
        seccomp::install(&filter).map_err(|e| (Step::Seccomp, e))
    })
}

/// Both probe checks, layers first. A host without Landlock or seccomp is
/// named as such even when the grant is missing too.
pub fn probe() -> Result<(), Failure> {
    layer_check()?;
    grant_check()
}

// ---------------------------------------------------------------------------
// Job setup
// ---------------------------------------------------------------------------

/// One declared mount: a host path bound at a path inside the job's root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub source: PathBuf,
    pub target: PathBuf,
    pub read_only: bool,
}

/// A fork's overlayfs layers. fastenv-ns mounts them at the job root inside
/// its own mount namespace (redesign-architecture.md G-3), never on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlay {
    /// Read-only layers, topmost first: the base, then its cache layers.
    pub lowers: Vec<PathBuf>,
    pub upper: PathBuf,
    pub work: PathBuf,
}

impl Overlay {
    /// The overlayfs mount data. `userxattr` keeps overlay metadata in the
    /// `user.overlay.*` namespace, the only one an unprivileged mount may set.
    pub fn mount_data(&self) -> String {
        let lowers: Vec<String> = self
            .lowers
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        format!(
            "lowerdir={},upperdir={},workdir={},userxattr",
            lowers.join(":"),
            self.upper.display(),
            self.work.display()
        )
    }
}

/// True when `p` is absolute, UTF-8, and holds none of the characters that
/// separate or escape overlayfs mount options (`,` `:` `\\`), so the mount
/// data cannot be steered to another layer.
pub fn overlay_path_ok(p: &Path) -> bool {
    p.is_absolute() && p.to_str().is_some_and(|s| !s.contains([',', ':', '\\']))
}

/// What `fastenv-ns run` sets up. The job's environment is fastenv-ns's own,
/// which fastenv builds exactly (nothing is inherited).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    pub root: PathBuf,
    /// When set, the root is this overlay, mounted at `root`.
    pub overlay: Option<Overlay>,
    pub binds: Vec<Bind>,
    pub cgroup: Option<PathBuf>,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    /// The image identity (uid, gid) mapped to the invoking one. Both are
    /// non-zero (`launcher::mapping`). `None` maps the invoking id to itself.
    pub map_user: Option<(u32, u32)>,
    /// Hold the job at the prepare barrier on BARRIER_FD until released.
    pub barrier: bool,
    /// The relay table the agent serves inside the job, when the daemon
    /// installed the job's ends of its setup-time socketpairs at
    /// `relay::RELAY_FD_BASE..`. `None` is a job with loopback and nothing
    /// else.
    pub relay: Option<crate::relay::AgentSpec>,
    /// `root` is a pinned, verified, immutable image tree (launcher feature `pinned-root`,
    /// `fastenv-hold-launcher-mounts-implementation`). The launcher never writes into it: it makes the
    /// root bind read-only before any other mount and mounts only onto directories the tree already
    /// holds. A bind, `/proc`, `/dev` or `/tmp` that the tree lacks fails the setup with `ENOENT`
    /// instead of being created, because making one would change the tree the daemon verified.
    pub pinned_root: bool,
}

impl RunSpec {
    /// The argv fastenv passes to fastenv-ns for this spec.
    pub fn to_args(&self) -> Vec<std::ffi::OsString> {
        let mut a: Vec<std::ffi::OsString> = vec!["run".into(), "--root".into()];
        a.push(self.root.clone().into());
        if let Some(o) = &self.overlay {
            for l in &o.lowers {
                a.push("--overlay-lower".into());
                a.push(l.clone().into());
            }
            a.push("--overlay-upper".into());
            a.push(o.upper.clone().into());
            a.push("--overlay-work".into());
            a.push(o.work.clone().into());
        }
        for b in &self.binds {
            a.push("--bind".into());
            a.push(b.source.clone().into());
            a.push(b.target.clone().into());
            a.push(if b.read_only { "ro" } else { "rw" }.into());
        }
        if let Some(cg) = &self.cgroup {
            a.push("--cgroup".into());
            a.push(cg.clone().into());
        }
        if let Some((uid, gid)) = self.map_user {
            a.push("--map-user".into());
            a.push(format!("{uid}:{gid}").into());
        }
        if self.barrier {
            a.push("--barrier".into());
        }
        if self.pinned_root {
            a.push("--pinned-root".into());
        }
        if let Some(r) = &self.relay {
            a.push("--relay".into());
            a.push(r.to_arg().into());
        }
        a.push("--cwd".into());
        a.push(self.cwd.clone().into());
        a.push("--".into());
        a.extend(self.command.iter().map(Into::into));
        a
    }

    /// Parse the argv after `run`. Every path must be absolute.
    pub fn parse(args: &[std::ffi::OsString]) -> Result<RunSpec, String> {
        let mut root = None;
        let mut lowers = Vec::new();
        let mut upper = None;
        let mut work = None;
        let mut binds = Vec::new();
        let mut cgroup = None;
        let mut cwd = PathBuf::from("/");
        let mut map_user = None;
        let mut barrier = false;
        let mut pinned_root = false;
        let mut relay = None;
        let mut i = 0;
        let abs = |v: Option<&std::ffi::OsString>, what: &str| -> Result<PathBuf, String> {
            let p = PathBuf::from(v.ok_or_else(|| format!("{what} needs a value"))?);
            if p.is_absolute() {
                Ok(p)
            } else {
                Err(format!("{what} must be an absolute path"))
            }
        };
        while i < args.len() {
            match args[i].to_str() {
                Some("--root") => {
                    root = Some(abs(args.get(i + 1), "--root")?);
                    i += 2;
                }
                Some("--overlay-lower") => {
                    lowers.push(abs(args.get(i + 1), "--overlay-lower")?);
                    i += 2;
                }
                Some("--overlay-upper") => {
                    upper = Some(abs(args.get(i + 1), "--overlay-upper")?);
                    i += 2;
                }
                Some("--overlay-work") => {
                    work = Some(abs(args.get(i + 1), "--overlay-work")?);
                    i += 2;
                }
                Some("--bind") => {
                    let source = abs(args.get(i + 1), "--bind source")?;
                    let target = abs(args.get(i + 2), "--bind target")?;
                    let read_only = match args.get(i + 3).and_then(|m| m.to_str()) {
                        Some("ro") => true,
                        Some("rw") => false,
                        _ => return Err("--bind mode must be ro or rw".to_owned()),
                    };
                    binds.push(Bind {
                        source,
                        target,
                        read_only,
                    });
                    i += 4;
                }
                Some("--cgroup") => {
                    cgroup = Some(abs(args.get(i + 1), "--cgroup")?);
                    i += 2;
                }
                Some("--cwd") => {
                    cwd = abs(args.get(i + 1), "--cwd")?;
                    i += 2;
                }
                Some("--map-user") => {
                    let v = args.get(i + 1).and_then(|v| v.to_str()).unwrap_or("");
                    map_user = Some(parse_map_user(v)?);
                    i += 2;
                }
                Some("--barrier") => {
                    barrier = true;
                    i += 1;
                }
                Some("--pinned-root") => {
                    pinned_root = true;
                    i += 1;
                }
                Some("--relay") => {
                    let v = args
                        .get(i + 1)
                        .and_then(|v| v.to_str())
                        .ok_or("--relay needs a relay table")?;
                    let spec = crate::relay::AgentSpec::parse(v)?;
                    if spec.endpoints.len() > crate::relay::MAX_ENDPOINTS {
                        return Err("--relay names more endpoints than the bound".to_owned());
                    }
                    if spec.fd_count() > crate::relay::MAX_SLOTS_PER_GRANT as usize {
                        return Err("--relay names more pairs than the bound".to_owned());
                    }
                    relay = Some(spec);
                    i += 2;
                }
                Some("--") => {
                    i += 1;
                    break;
                }
                _ => return Err(format!("unknown argument {:?}", args[i])),
            }
        }
        let command: Vec<String> = args[i..]
            .iter()
            .map(|a| a.to_str().map(str::to_owned).ok_or("command is not UTF-8"))
            .collect::<Result<_, _>>()?;
        if command.is_empty() {
            return Err("no command after --".to_owned());
        }
        let overlay = match (lowers.is_empty(), upper, work) {
            (true, None, None) => None,
            (false, Some(upper), Some(work)) => Some(Overlay {
                lowers,
                upper,
                work,
            }),
            _ => {
                return Err(
                    "an overlay needs --overlay-lower, --overlay-upper and --overlay-work"
                        .to_owned(),
                )
            }
        };
        if pinned_root && overlay.is_some() {
            return Err("--pinned-root cannot be combined with an overlay".to_owned());
        }
        if let Some(o) = &overlay {
            let all = o.lowers.iter().chain([&o.upper, &o.work]);
            if let Some(bad) = all.into_iter().find(|p| !overlay_path_ok(p)) {
                return Err(format!(
                    "overlay path {} holds a ',', ':' or '\\', or is not UTF-8",
                    bad.display()
                ));
            }
        }
        Ok(RunSpec {
            root: root.ok_or("--root is required")?,
            overlay,
            binds,
            cgroup,
            cwd,
            command,
            map_user,
            barrier,
            relay,
            pinned_root,
        })
    }
}

/// Parse `--map-user UID:GID`. Both numeric and non-zero: an image that needs
/// root inside its user namespace is refused, never mapped (no root core).
pub fn parse_map_user(v: &str) -> Result<(u32, u32), String> {
    let (u, g) = v
        .split_once(':')
        .ok_or_else(|| format!("--map-user {v:?} must be UID:GID"))?;
    let uid: u32 = u
        .parse()
        .map_err(|_| format!("--map-user uid {u:?} is not a number"))?;
    let gid: u32 = g
        .parse()
        .map_err(|_| format!("--map-user gid {g:?} is not a number"))?;
    if uid == 0 || gid == 0 {
        return Err(format!(
            "--map-user {uid}:{gid} maps root; an image that needs root is refused"
        ));
    }
    Ok((uid, gid))
}

fn set_no_new_privs() -> Result<(), Failure> {
    // SAFETY: prctl with integer arguments.
    check(
        unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } as libc::c_long,
        Step::NoNewPrivs,
    )
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

/// Empty the bounding, ambient, effective, permitted, and inheritable sets.
pub fn drop_all_capabilities() -> Result<(), Failure> {
    // The bounding set first: dropping it needs CAP_SETPCAP, which the
    // capset below removes.
    for cap in 0..64 {
        // SAFETY: prctl with integer arguments.
        let rc = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) };
        if rc < 0 {
            let e = errno();
            if e == libc::EINVAL {
                break;
            }
            return Err((Step::Capabilities, e));
        }
    }
    // SAFETY: prctl with integer arguments.
    check(
        unsafe {
            libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_CLEAR_ALL,
                0,
                0,
                0,
            )
        } as libc::c_long,
        Step::Capabilities,
    )?;
    let header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [CapData {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    // SAFETY: header and data are the v3 capset layout.
    check(
        unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) },
        Step::Capabilities,
    )
}

/// The mount flags of `path` that a bind remount in a user namespace must
/// keep, because the kernel locks them.
fn locked_flags(path: &CStr) -> libc::c_ulong {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: st is a valid statvfs buffer.
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } < 0 {
        return 0;
    }
    let mut flags = 0;
    for (st_flag, ms_flag) in [
        (libc::ST_NOSUID, libc::MS_NOSUID),
        (libc::ST_NODEV, libc::MS_NODEV),
        (libc::ST_NOEXEC, libc::MS_NOEXEC),
        (libc::ST_NOATIME, libc::MS_NOATIME),
        (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
        (libc::ST_RELATIME, libc::MS_RELATIME),
    ] {
        if st.f_flag & st_flag != 0 {
            flags |= ms_flag;
        }
    }
    flags
}

fn mount(
    source: Option<&CStr>,
    target: &CStr,
    fstype: Option<&CStr>,
    flags: libc::c_ulong,
    data: Option<&CStr>,
    step: Step,
) -> Result<(), Failure> {
    let p = |c: Option<&CStr>| c.map_or(std::ptr::null(), CStr::as_ptr);
    // SAFETY: every pointer is null or a NUL-terminated string.
    let rc = unsafe { libc::mount(p(source), target.as_ptr(), p(fstype), flags, p(data).cast()) };
    check(rc as libc::c_long, step)
}

fn bind(source: &CStr, target: &CStr, read_only: bool, step: Step) -> Result<(), Failure> {
    mount(
        Some(source),
        target,
        None,
        libc::MS_BIND | libc::MS_REC,
        None,
        step,
    )?;
    if read_only {
        let flags = libc::MS_BIND
            | libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | locked_flags(target);
        mount(None, target, None, flags, None, step)?;
    }
    Ok(())
}

/// Create `rel` under `root` as a directory (or as an empty file when
/// `file`), refusing any symlink on the way so a mount cannot be steered
/// outside the root.
fn ensure_under(root: &Path, rel: &Path, file: bool) -> Result<PathBuf, Failure> {
    let mut at = root.to_path_buf();
    let parts: Vec<_> = rel
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err((Step::BindMount, libc::EINVAL));
    }
    for (n, part) in parts.iter().enumerate() {
        at.push(part);
        let last = n + 1 == parts.len();
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => return Err((Step::BindMount, libc::ELOOP)),
            Ok(m) if !last && !m.is_dir() => return Err((Step::BindMount, libc::ENOTDIR)),
            Ok(_) => {}
            Err(_) if last && file => {
                std::fs::File::create(&at).map_err(|e| (Step::BindMount, os_errno(&e)))?;
            }
            Err(_) => {
                std::fs::create_dir(&at).map_err(|e| (Step::BindMount, os_errno(&e)))?;
            }
        }
    }
    Ok(at)
}

/// As [`ensure_under`], but creates nothing: the path must already exist under `root` as a real
/// (non-symlink) directory, or as a file when `file`. A pinned image tree is immutable, so a missing
/// mount point is `ENOENT`, never a new directory.
fn require_under(root: &Path, rel: &Path, file: bool) -> Result<PathBuf, Failure> {
    let mut at = root.to_path_buf();
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err((Step::BindMount, libc::EINVAL));
    }
    let parts: Vec<_> = rel
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    for (n, part) in parts.iter().enumerate() {
        at.push(part);
        let last = n + 1 == parts.len();
        let m = std::fs::symlink_metadata(&at).map_err(|e| (Step::BindMount, os_errno(&e)))?;
        if m.file_type().is_symlink() {
            return Err((Step::BindMount, libc::ELOOP));
        }
        if (!last || !file) && !m.is_dir() {
            return Err((Step::BindMount, libc::ENOTDIR));
        }
    }
    Ok(at)
}

fn os_errno(e: &std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

const DEV_NODES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];

/// Build the job's file tree under `spec.root` and pivot into it. Runs as
/// PID 1 of the new PID namespace, inside the new mount namespace.
fn build_root(spec: &RunSpec) -> Result<(), Failure> {
    make_mount_private()?;
    let root = cstr(&spec.root);
    match &spec.overlay {
        // The overlay mount is itself a mount point, which pivot_root needs.
        // Writes land in the fork's upper dir on the host.
        Some(o) => {
            let data =
                CString::new(o.mount_data()).map_err(|_| (Step::OverlayMount, libc::EINVAL))?;
            mount(
                Some(c"overlay"),
                &root,
                Some(c"overlay"),
                libc::MS_NOSUID | libc::MS_NODEV,
                Some(&data),
                Step::OverlayMount,
            )?;
        }
        // A pinned image tree is read-only from its first mount: nothing below can write into it,
        // and a mount point the tree lacks is refused instead of created.
        None => bind(&root, &root, spec.pinned_root, Step::BindMount)?,
    }
    // Where this job's mount points come from: made under the root, or required to exist in it.
    let under = |rel: &Path, file: bool| {
        if spec.pinned_root {
            require_under(&spec.root, rel, file)
        } else {
            ensure_under(&spec.root, rel, file)
        }
    };

    for b in &spec.binds {
        let file = std::fs::metadata(&b.source)
            .map(|m| !m.is_dir())
            .unwrap_or(false);
        let target = under(&b.target, file)?;
        bind(
            &cstr(&b.source),
            &cstr(&target),
            b.read_only,
            Step::BindMount,
        )?;
    }

    let proc_dir = cstr(&under(Path::new("proc"), false)?);
    mount(
        Some(c"proc"),
        &proc_dir,
        Some(c"proc"),
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        None,
        Step::ProcMount,
    )?;

    let dev = under(Path::new("dev"), false)?;
    mount(
        Some(c"tmpfs"),
        &cstr(&dev),
        Some(c"tmpfs"),
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some(c"mode=755,size=64k"),
        Step::DevMount,
    )?;
    for node in DEV_NODES {
        let host = PathBuf::from("/dev").join(node);
        if !host.exists() {
            continue;
        }
        let inside = dev.join(node);
        std::fs::File::create(&inside).map_err(|e| (Step::DevMount, os_errno(&e)))?;
        bind(&cstr(&host), &cstr(&inside), false, Step::DevMount)?;
    }
    for (name, to) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        std::os::unix::fs::symlink(to, dev.join(name))
            .map_err(|e| (Step::DevMount, os_errno(&e)))?;
    }

    let tmp = cstr(&under(Path::new("tmp"), false)?);
    mount(
        Some(c"tmpfs"),
        &tmp,
        Some(c"tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(c"mode=1777"),
        Step::TmpMount,
    )?;

    // pivot_root(".", ".") stacks the old root on the new one; the detach
    // that follows removes every host path from the namespace.
    // SAFETY: chdir and pivot_root on NUL-terminated paths.
    check(
        unsafe { libc::chdir(root.as_ptr()) } as libc::c_long,
        Step::PivotRoot,
    )?;
    check(
        unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) },
        Step::PivotRoot,
    )?;
    check(
        unsafe { libc::umount2(c".".as_ptr(), libc::MNT_DETACH) } as libc::c_long,
        Step::PivotRoot,
    )?;
    check(
        unsafe { libc::chdir(c"/".as_ptr()) } as libc::c_long,
        Step::PivotRoot,
    )?;

    let ro = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | locked_flags(c"/");
    mount(None, c"/", None, ro, None, Step::RootReadOnly)?;
    Ok(())
}

fn set_hostname() -> Result<(), Failure> {
    let name = b"fastenv";
    // SAFETY: name is a valid buffer of the given length.
    check(
        unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) } as libc::c_long,
        Step::Hostname,
    )
}

/// Bring up loopback in the job's own network namespace (I-3). Nothing else
/// is configured, so the job has no route out: the only way across that line
/// is the bounded TCP relay (`relay.rs`), which carries bytes over
/// setup-time socketpairs and adds no route, bridge or firewall rule.
pub fn loopback_up() -> Result<(), Failure> {
    // SAFETY: a plain datagram socket for the interface ioctls.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err((Step::Loopback, errno()));
    }
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (i, b) in b"lo".iter().enumerate() {
        req.ifr_name[i] = *b as libc::c_char;
    }
    // SAFETY: req is a valid ifreq for SIOCGIFFLAGS and SIOCSIFFLAGS.
    let result = (|| {
        check(
            unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut req) } as libc::c_long,
            Step::Loopback,
        )?;
        unsafe { req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short };
        check(
            unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS, &req) } as libc::c_long,
            Step::Loopback,
        )
    })();
    unsafe { libc::close(fd) };
    result
}

/// The Landlock rules for a job: read and execute on its root, full access
/// on its writable mounts, /tmp, and the /dev nodes.
fn job_ruleset(spec: &RunSpec) -> landlock::Ruleset {
    let all = u64::MAX;
    let mut rules = vec![landlock::Rule {
        path: CString::new("/").unwrap(),
        access: landlock::READ_EXEC,
        is_file: false,
    }];
    let mut add = |p: &Path, access: u64, is_file: bool| {
        rules.push(landlock::Rule {
            path: cstr(p),
            access,
            is_file,
        })
    };
    add(Path::new("/tmp"), all, false);
    for node in DEV_NODES {
        let p = PathBuf::from("/dev").join(node);
        if p.exists() {
            add(&p, all, true);
        }
    }
    for b in &spec.binds {
        if !b.read_only {
            let is_file = std::fs::metadata(&b.target)
                .map(|m| !m.is_dir())
                .unwrap_or(false);
            add(&b.target, all, is_file);
        }
    }
    landlock::Ruleset { rules }
}

fn report(status_fd: i32, (step, e): Failure) {
    if status_fd != 2 {
        let line = format!("{} {}\n", step as u8, e);
        // SAFETY: line is a valid buffer; a failed write leaves the exit code.
        unsafe { libc::write(status_fd, line.as_ptr().cast(), line.len()) };
    }
    let human = format!(
        "fastenv-ns: setup failed at {}: {}\n",
        step.name(),
        errno_name(e)
    );
    unsafe { libc::write(2, human.as_ptr().cast(), human.len()) };
}

/// Hold at the prepare barrier: say "prepared" on the status fd, then read one
/// byte from BARRIER_FD. Only BARRIER_RELEASE returns Ok. EOF is ECANCELED
/// (the daemon closed or died), another byte is EPROTO. It allocates nothing,
/// so a forked child of a multi-threaded process may call it.
pub fn hold_at_barrier(status_fd: i32) -> Result<(), Failure> {
    const LINE: &[u8] = b"prepared\n";
    if status_fd >= 0 {
        // SAFETY: LINE is a valid buffer. A failed write is not fatal: the
        // daemon that never sees "prepared" closes the barrier on its timeout.
        unsafe { libc::write(status_fd, LINE.as_ptr().cast(), LINE.len()) };
    }
    let mut byte = 0u8;
    loop {
        // SAFETY: reading one byte into a valid buffer.
        let n = unsafe { libc::read(BARRIER_FD, (&mut byte as *mut u8).cast(), 1) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n < 0 {
            return Err((Step::Barrier, errno()));
        }
        if n == 0 {
            return Err((Step::Barrier, libc::ECANCELED));
        }
        break;
    }
    // SAFETY: closing a descriptor this process owns.
    unsafe { libc::close(BARRIER_FD) };
    if byte == BARRIER_RELEASE {
        Ok(())
    } else {
        Err((Step::Barrier, libc::EPROTO))
    }
}

/// Read exactly `buf.len()` bytes from BARRIER_FD. EOF before the end is ECANCELED.
fn read_barrier_exact(buf: &mut [u8]) -> Result<(), Failure> {
    let mut at = 0;
    while at < buf.len() {
        // SAFETY: reading into the unread tail of a valid buffer.
        let n = unsafe { libc::read(BARRIER_FD, buf[at..].as_mut_ptr().cast(), buf.len() - at) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n < 0 {
            return Err((Step::Barrier, errno()));
        }
        if n == 0 {
            return Err((Step::Barrier, libc::ECANCELED));
        }
        at += n as usize;
    }
    Ok(())
}

/// Whether `block` is a well-formed release environment: one or more `NAME=VALUE` entries, each
/// ending in a NUL, each name non-empty and made of `[A-Za-z0-9_]` only. Allocates nothing.
pub fn release_env_well_formed(block: &[u8]) -> bool {
    if block.is_empty() || block[block.len() - 1] != 0 {
        return false;
    }
    for entry in block[..block.len() - 1].split(|b| *b == 0) {
        let Some(eq) = entry.iter().position(|b| *b == b'=') else {
            return false;
        };
        if eq == 0
            || !entry[..eq]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return false;
        }
    }
    true
}

/// Hold at the prepare barrier as [`hold_at_barrier`] does, and also accept
/// [`BARRIER_RELEASE_ENV`]: the release that carries environment variables. Returns how many bytes
/// of `buf` hold the released environment block, zero for a plain release. A block that is too
/// long, short or malformed is EPROTO and the job never runs. It allocates nothing, so a forked
/// child of a multi-threaded process may call it.
pub fn hold_at_barrier_env(
    status_fd: i32,
    buf: &mut [u8; RELEASE_ENV_MAX],
) -> Result<usize, Failure> {
    const LINE: &[u8] = b"prepared\n";
    if status_fd >= 0 {
        // SAFETY: LINE is a valid buffer. A failed write is not fatal, as in `hold_at_barrier`.
        unsafe { libc::write(status_fd, LINE.as_ptr().cast(), LINE.len()) };
    }
    let mut byte = [0u8; 1];
    let read = read_barrier_exact(&mut byte);
    let out = read.and_then(|()| match byte[0] {
        BARRIER_RELEASE => Ok(0),
        BARRIER_RELEASE_ENV => {
            let mut len = [0u8; 4];
            read_barrier_exact(&mut len)?;
            let n = u32::from_be_bytes(len) as usize;
            if n == 0 || n > RELEASE_ENV_MAX {
                return Err((Step::Barrier, libc::EPROTO));
            }
            read_barrier_exact(&mut buf[..n])?;
            if !release_env_well_formed(&buf[..n]) {
                return Err((Step::Barrier, libc::EPROTO));
            }
            Ok(n)
        }
        _ => Err((Step::Barrier, libc::EPROTO)),
    });
    // SAFETY: closing a descriptor this process owns.
    unsafe { libc::close(BARRIER_FD) };
    if out.is_err() {
        buf.fill(0);
    }
    out
}

/// Exec `argv` (a NULL-terminated pointer list) with this process's environment and, when `len`
/// is not zero, the released entries in `buf[..len]`, each of which replaces an inherited variable
/// of the same name. Allocates nothing. Returns the errno of the failed exec, after it wiped `buf`.
pub fn exec_with_release_env(
    argv: &[*const libc::c_char],
    buf: &mut [u8; RELEASE_ENV_MAX],
    len: usize,
) -> i32 {
    if len == 0 {
        // SAFETY: argv is NULL-terminated and points at live C strings.
        unsafe { libc::execvp(argv[0], argv.as_ptr()) };
        return errno();
    }
    let mut envp: [*const libc::c_char; RELEASE_ENV_MAX_PTRS + 1] =
        [std::ptr::null(); RELEASE_ENV_MAX_PTRS + 1];
    let mut n = 0;
    let block = &buf[..len];
    // The name of an inherited `NAME=VALUE` C string, without allocating.
    let replaced = |entry: *const libc::c_char| -> bool {
        // SAFETY: every environ entry is a NUL-terminated C string.
        let e = unsafe { std::ffi::CStr::from_ptr(entry) }.to_bytes();
        let Some(eq) = e.iter().position(|b| *b == b'=') else {
            return false;
        };
        block[..len - 1]
            .split(|b| *b == 0)
            .any(|r| r.len() > eq && r[..eq] == e[..eq] && r[eq] == b'=')
    };
    extern "C" {
        static environ: *const *const libc::c_char;
    }
    // SAFETY: environ is the process's NULL-terminated environment.
    let mut p = unsafe { environ };
    let mut overflow = false;
    while !p.is_null() {
        // SAFETY: p walks the NULL-terminated environ array.
        let entry = unsafe { *p };
        if entry.is_null() {
            break;
        }
        if !replaced(entry) {
            if n == RELEASE_ENV_MAX_PTRS {
                overflow = true;
                break;
            }
            envp[n] = entry;
            n += 1;
        }
        p = unsafe { p.add(1) };
    }
    let mut start = 0;
    for i in 0..len {
        if block[i] == 0 {
            if n == RELEASE_ENV_MAX_PTRS {
                overflow = true;
                break;
            }
            envp[n] = block[start..].as_ptr().cast();
            n += 1;
            start = i + 1;
        }
    }
    let e = if overflow {
        libc::E2BIG
    } else {
        // SAFETY: argv and envp are NULL-terminated arrays of live C strings.
        unsafe { libc::execvpe(argv[0], argv.as_ptr(), envp.as_ptr()) };
        errno()
    };
    buf.fill(0);
    e
}

/// The job child: privilege drop, hygiene layers, the barrier if asked, then
/// execve. Nothing runs between the barrier's release and the execve.
fn exec_job(
    spec: &RunSpec,
    ruleset: &landlock::Ruleset,
    filter: &[seccomp::Insn],
    status_fd: i32,
) -> Failure {
    let argv: Vec<CString> = spec
        .command
        .iter()
        .map(|a| CString::new(a.as_bytes()).unwrap_or_default())
        .collect();
    let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let steps = || -> Result<(), Failure> {
        set_no_new_privs()?;
        drop_all_capabilities()?;
        ruleset.install()?;
        seccomp::install(filter).map_err(|e| (Step::Seccomp, e))?;
        Ok(())
    };
    if let Err(f) = steps() {
        return f;
    }
    let mut env_buf = [0u8; RELEASE_ENV_MAX];
    let mut env_len = 0;
    if spec.barrier {
        match hold_at_barrier_env(status_fd, &mut env_buf) {
            Ok(n) => env_len = n,
            Err(f) => return f,
        }
    }
    // Keep only stdio and the status fd, which closes on a successful exec.
    unsafe {
        libc::fcntl(STATUS_FD, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::close_range(STATUS_FD as u32 + 1, u32::MAX, 0);
    }
    let e = exec_with_release_env(&ptrs, &mut env_buf, env_len);
    (Step::Execve, e)
}

/// What a nested scope adds to the top-level setup. All of it is absent for the legacy launch, so a
/// launch without `--nest-*` runs exactly the code it ran before.
struct Ctx<'a> {
    /// This scope's own policy. `Some` makes PID 1 fork a spawner before the payload.
    policy: Option<&'a nest::Policy>,
    /// `cgroup.procs` of the scope's leaf, opened by the host. The setup process writes `0` to it.
    cgroup_fd: Option<i32>,
    /// The mounted objects the setup must find, compared with those the parent's launcher resolved.
    expect: Vec<(PathBuf, (u64, u64))>,
    is_static: bool,
}

/// After the root is pivoted, every object the parent's launcher resolved beneath a pinned grant must be
/// the object now mounted at its target. A path that was swapped between the resolve and the mount shows
/// up here as a different (device, inode), and the setup ends before any payload runs.
fn verify_objects(expect: &[(PathBuf, (u64, u64))]) -> Result<(), Failure> {
    use std::os::unix::fs::MetadataExt;
    for (target, (dev, ino)) in expect {
        let m = std::fs::metadata(target).map_err(|e| (Step::BindMount, os_errno(&e)))?;
        if (m.dev(), m.ino()) != (*dev, *ino) {
            return Err((Step::BindMount, libc::EXDEV));
        }
    }
    Ok(())
}

/// PID 1 of the job's PID namespace.
fn pid_one(spec: &RunSpec, status_fd: i32, ctx: &Ctx) -> i32 {
    // SAFETY: prctl with integer arguments.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
    let setup = || -> Result<(), Failure> {
        build_root(spec)?;
        verify_objects(&ctx.expect)?;
        set_hostname()?;
        loopback_up()?;
        check(
            unsafe { libc::chdir(cstr(&spec.cwd).as_ptr()) } as libc::c_long,
            Step::Chdir,
        )
    };
    if let Err(f) = setup() {
        report(status_fd, f);
        return SETUP_FAILED;
    }
    if let Some(policy) = ctx.policy {
        if let Err(f) = start_spawner(policy, spec, status_fd, ctx.is_static) {
            report(status_fd, f);
            return SETUP_FAILED;
        }
    }
    // The relay agent, before the job and inside the job's own network
    // namespace. It holds the job's ends of the daemon's setup-time
    // socketpairs and is the only process in here that does: PID 1 closes
    // every one of them below, and the job's own close_range in `exec_job`
    // closes them before execve. A relay that cannot be started is a setup
    // failure, not a job that runs without its network.
    if let Some(relay) = &spec.relay {
        match start_relay_agent(relay) {
            Ok(()) => {}
            Err(f) => {
                report(status_fd, f);
                return SETUP_FAILED;
            }
        }
    }
    let ruleset = job_ruleset(spec);
    let filter = seccomp::job_filter();
    // SAFETY: PID 1 is single-threaded; the child runs exec_job and exits.
    let job = unsafe { libc::fork() };
    if job < 0 {
        report(status_fd, (Step::Fork, errno()));
        return SETUP_FAILED;
    }
    if job == 0 {
        if ctx.policy.is_some() {
            // The payload never holds the order channel, not even until it execs.
            unsafe { libc::close(ORDER_FD) };
        }
        let f = exec_job(spec, &ruleset, filter.as_slice(), status_fd);
        report(status_fd, f);
        unsafe {
            libc::_exit(if f.0 == Step::Execve {
                127
            } else {
                SETUP_FAILED
            })
        };
    }
    unsafe { libc::close(status_fd) };
    if spec.barrier {
        // Only the job reads the barrier.
        unsafe { libc::close(BARRIER_FD) };
    }
    if ctx.policy.is_some() {
        // Only the spawner reads the order channel. A copy here would keep it open after the spawner died.
        unsafe { libc::close(ORDER_FD) };
    }
    // PID 1 keeps nothing it does not need while it reaps.
    let _ = set_no_new_privs();
    let _ = drop_all_capabilities();
    loop {
        let mut status = 0;
        // SAFETY: status is a valid int.
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid == job {
            // Returning ends PID 1, and the kernel kills every process left
            // in the namespace.
            return exit_code(status);
        }
        if pid < 0 && errno() != libc::EINTR {
            return 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Nested scopes (launcher feature `nest-scope`)
// ---------------------------------------------------------------------------
//
// Canonical docs: crates/fastenv/src/ns/nest/mod.rs, docs/technical/fastenv-nesting.md Candidate A.
//
// A scope launched with `--nest-*` gets a spawner beside its payload. The spawner holds no capability
// (empty sets, no_new_privs, not dumpable) and is never under the payload's seccomp or Landlock. It
// creates a child scope by forking a setup process that runs `setup_and_fork_with` again, from inside
// this scope's PID, mount and user namespaces, so the child's PID namespace is a descendant of this
// one's and its processes are in this scope's PID namespace tree. That setup process holds only the
// capabilities of the user namespace it creates, and drops them before its own PID 1 forks the
// payload, exactly as the top-level launcher does. Nothing here asks the host grant for more.

/// Fork this scope's spawner and return once it has pinned the scope's policy, so the payload that is
/// forked next cannot run before the authority it will be judged against exists.
fn start_spawner(
    policy: &nest::Policy,
    spec: &RunSpec,
    status_fd: i32,
    is_static: bool,
) -> Result<(), Failure> {
    // Nothing a parent's launch left open above the order channel is needed any more.
    // SAFETY: close_range on descriptor numbers this process owns.
    unsafe { libc::close_range(ORDER_FD as u32 + 1, u32::MAX, 0) };
    let mut ready = [0i32; 2];
    // SAFETY: ready is a valid two-int buffer.
    check(
        unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) } as libc::c_long,
        Step::NestSpawner,
    )?;
    // SAFETY: PID 1 is single-threaded; the child runs the spawner and exits.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let e = errno();
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
        }
        return Err((Step::NestSpawner, e));
    }
    if pid == 0 {
        unsafe { libc::close(ready[0]) };
        let code = run_spawner(policy, spec.barrier, status_fd, ready[1], is_static);
        unsafe { libc::_exit(code) };
    }
    unsafe { libc::close(ready[1]) };
    let mut byte = 0u8;
    let n = loop {
        // SAFETY: reading one byte into a valid buffer.
        let n = unsafe { libc::read(ready[0], (&mut byte as *mut u8).cast(), 1) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        break n;
    };
    unsafe { libc::close(ready[0]) };
    if n == 1 && byte == 1 {
        Ok(())
    } else {
        Err((Step::NestSpawner, libc::ECANCELED))
    }
}

/// The spawner process: drop everything, pin the policy, tell PID 1, serve orders.
fn run_spawner(
    policy: &nest::Policy,
    barrier: bool,
    status_fd: i32,
    ready_fd: i32,
    is_static: bool,
) -> i32 {
    // SAFETY: prctl and descriptor calls with integer arguments.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
    let _ = (barrier, status_fd);
    // Hold descriptors 3 and 4 on /dev/null, so a descriptor this process opens never takes a number a
    // child's status or barrier pipe is moved to, and so the scope's own status and barrier pipes are
    // closed here: only PID 1 and the payload hold them.
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    if null < 0 {
        return SETUP_FAILED;
    }
    unsafe {
        libc::dup2(null, STATUS_FD);
        libc::dup2(null, BARRIER_FD);
        if null > BARRIER_FD {
            libc::close(null);
        }
    }
    if set_no_new_privs().is_err() || drop_all_capabilities().is_err() {
        return SETUP_FAILED;
    }
    // SAFETY: prctl with integer arguments. A payload of the same user cannot ptrace or read it.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    let authority = match nest::ParentAuthority::pin(policy.clone()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("fastenv-ns: spawner: {e}");
            return SETUP_FAILED;
        }
    };
    // SAFETY: writing one byte from a valid buffer, then closing our end.
    unsafe {
        libc::write(ready_fd, [1u8].as_ptr().cast(), 1);
        libc::close(ready_fd);
    }
    // SAFETY: ORDER_FD was checked open by the launcher and nothing else in this process owns it.
    let sock = unsafe { std::os::fd::FromRawFd::from_raw_fd(ORDER_FD) };
    nest::spawner::serve(sock, authority, &mut NsLaunch { is_static })
}

/// The real `Launch`: fork a setup process that builds the child scope in this scope's namespaces.
struct NsLaunch {
    is_static: bool,
}

impl nest::spawner::Launch for NsLaunch {
    fn launch(&mut self, plan: nest::spawner::LaunchPlan) -> std::io::Result<i32> {
        use std::os::fd::AsRawFd;
        // The mounts are made by path, in the child's own copy of this mount namespace, because a bind
        // cannot take its source from a descriptor of another mount namespace's mount. The path is read
        // from the descriptor now and the mounted object is compared with the descriptor's afterwards.
        let at = |fd: &std::os::fd::OwnedFd| -> std::io::Result<PathBuf> {
            let p = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
            if !p.is_absolute() || p.to_string_lossy().ends_with(" (deleted)") {
                return Err(std::io::Error::from_raw_os_error(libc::ENOENT));
            }
            Ok(p)
        };
        let c = &plan.confined;
        let mut binds = Vec::new();
        let mut expect = vec![(PathBuf::from("/"), c.root_object)];
        for b in &c.binds {
            binds.push(Bind {
                source: at(&b.fd)?,
                target: b.target.clone(),
                read_only: b.access == nest::Access::ReadOnly,
            });
            expect.push((b.target.clone(), b.object));
        }
        let spec = RunSpec {
            root: at(&c.root)?,
            overlay: None,
            binds,
            cgroup: None,
            cwd: plan.cwd.clone(),
            command: plan.command.clone(),
            map_user: c.map_user,
            barrier: true,
            // A nested scope has no relay: its network is the private loopback the order allowed.
            relay: None,
            pinned_root: false,
        };
        let policy = plan.own_order.as_ref().map(|_| c.child_policy.clone());
        // SAFETY: the spawner is single-threaded; the child runs the setup and exits.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pid == 0 {
            let code = nested_setup(&spec, &plan, policy.as_ref(), expect, self.is_static);
            unsafe { libc::_exit(code) };
        }
        Ok(pid)
    }
}

/// The setup process of a child scope, in the spawner's namespaces. Runs `setup_and_fork_with` with the
/// child's pipes at the descriptor numbers the launcher protocol fixes.
fn nested_setup(
    spec: &RunSpec,
    plan: &nest::spawner::LaunchPlan,
    policy: Option<&nest::Policy>,
    expect: Vec<(PathBuf, (u64, u64))>,
    is_static: bool,
) -> i32 {
    use std::os::fd::AsRawFd;
    // SAFETY: prctl and descriptor calls with integer arguments.
    unsafe {
        // The spawner is not dumpable, and a non-dumpable process cannot open the map files of the user
        // namespace it creates. `enter_user_namespace` makes the process non-dumpable again before it
        // writes them, and refuses if a tracer attached in between, as at the top level.
        libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0);
        if libc::dup2(plan.status.as_raw_fd(), STATUS_FD) < 0
            || libc::dup2(plan.barrier.as_raw_fd(), BARRIER_FD) < 0
        {
            return SETUP_FAILED;
        }
        match &plan.own_order {
            Some(order) => {
                if libc::dup2(order.as_raw_fd(), ORDER_FD) < 0 {
                    return SETUP_FAILED;
                }
            }
            None => {
                libc::close(ORDER_FD);
            }
        }
    }
    let ctx = Ctx {
        policy,
        cgroup_fd: Some(plan.cgroup_procs.as_raw_fd()),
        expect,
        is_static,
    };
    match setup_and_fork_with(spec, STATUS_FD, is_static, &ctx) {
        Ok(code) => code,
        Err(f) => {
            report(STATUS_FD, f);
            SETUP_FAILED
        }
    }
}

/// Fork the relay agent and then close every relay descriptor in PID 1, so the
/// agent is the only process in the job's namespaces that holds one. The agent
/// keeps no other descriptor: it closes the status fd and the barrier fd before
/// it serves anything.
fn start_relay_agent(relay: &crate::relay::AgentSpec) -> Result<(), Failure> {
    use crate::relay::RELAY_FD_BASE;
    let count = relay.fd_count() as i32;
    // Every descriptor the table names must actually be here. A table that
    // names one the launcher did not install is a refusal, never a relay that
    // half works.
    for fd in RELAY_FD_BASE..RELAY_FD_BASE + count {
        // SAFETY: fcntl on a descriptor number.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return Err((Step::RelayFd, libc::EBADF));
        }
    }
    let spec = relay.clone();
    // SAFETY: PID 1 is single-threaded, so the child may allocate and start
    // threads of its own after the fork.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err((Step::RelayAgent, errno()));
    }
    if pid == 0 {
        // SAFETY: plain prctl and close calls in a fresh single-threaded child.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            libc::close(STATUS_FD);
            libc::close(BARRIER_FD);
            libc::close_range(RELAY_FD_BASE as u32 + count as u32, u32::MAX, 0);
        }
        // The agent carries bytes and nothing else: it needs no privilege and
        // keeps none.
        let _ = set_no_new_privs();
        let _ = drop_all_capabilities();
        let code = crate::relay::agent::run(&spec);
        // SAFETY: the agent is done; nothing of PID 1 runs in this child.
        unsafe { libc::_exit(code) };
    }
    // PID 1 keeps no relay descriptor, so a pair closes when the agent ends.
    for fd in RELAY_FD_BASE..RELAY_FD_BASE + count {
        // SAFETY: a close of a descriptor this process owns.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

/// `fastenv-ns run`: set up the namespaces and run the job. Returns the
/// process exit code.
pub fn run(spec: &RunSpec, status_fd: i32, is_static: bool) -> i32 {
    run_scope(spec, status_fd, is_static, None)
}

/// `run`, for a scope that may create child scopes. `policy` is its committed policy: the launcher pins
/// it and forks a spawner for it before the payload exists. `None` is the legacy launch, unchanged.
pub fn run_scope(
    spec: &RunSpec,
    status_fd: i32,
    is_static: bool,
    policy: Option<&nest::Policy>,
) -> i32 {
    let ctx = Ctx {
        policy,
        cgroup_fd: None,
        expect: Vec::new(),
        is_static,
    };
    match setup_and_fork_with(spec, status_fd, is_static, &ctx) {
        Ok(code) => code,
        Err(f) => {
            report(status_fd, f);
            SETUP_FAILED
        }
    }
}

#[cfg(test)]
fn setup_and_fork(spec: &RunSpec, status_fd: i32, is_static: bool) -> Result<i32, Failure> {
    let ctx = Ctx {
        policy: None,
        cgroup_fd: None,
        expect: Vec::new(),
        is_static,
    };
    setup_and_fork_with(spec, status_fd, is_static, &ctx)
}

fn setup_and_fork_with(
    spec: &RunSpec,
    status_fd: i32,
    is_static: bool,
    ctx: &Ctx,
) -> Result<i32, Failure> {
    if !is_static {
        return Err((Step::NotStatic, libc::ENOEXEC));
    }
    // SAFETY: fcntl on a descriptor number.
    if ctx.policy.is_some() && unsafe { libc::fcntl(ORDER_FD, libc::F_GETFD) } < 0 {
        return Err((Step::NestSpawner, libc::EBADF));
    }
    // SAFETY: plain id and process queries.
    let (uid, euid, parent) = unsafe { (libc::getuid(), libc::geteuid(), libc::getppid()) };
    if uid == 0 || euid == 0 {
        return Err((Step::RootUid, libc::EPERM));
    }
    if let Some((uid, gid)) = spec.map_user {
        // Parse refuses a zero id too. This holds for a spec built in code.
        if uid == 0 || gid == 0 {
            return Err((Step::RootUid, libc::EPERM));
        }
    }
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
    if unsafe { libc::getppid() } != parent {
        return Err((Step::ParentGone, libc::ESRCH));
    }
    // SAFETY: fcntl on a descriptor number.
    if spec.barrier && unsafe { libc::fcntl(BARRIER_FD, libc::F_GETFD) } < 0 {
        return Err((Step::Barrier, libc::EBADF));
    }
    if let Some(cg) = &spec.cgroup {
        std::fs::write(cg.join("cgroup.procs"), b"0")
            .map_err(|e| (Step::CgroupJoin, os_errno(&e)))?;
    }
    if let Some(fd) = ctx.cgroup_fd {
        // The host opened the child's leaf; this moves this process, and so everything it makes, into it
        // before any namespace or allocation of the workload exists.
        write_all(fd, b"0", Step::CgroupJoin)?;
    }
    enter_user_namespace(&IdMaps::for_user(spec.map_user))?;
    check(
        unsafe { libc::unshare(libc::CLONE_NEWNS) } as libc::c_long,
        Step::MountNamespace,
    )?;
    check(
        unsafe {
            libc::unshare(
                libc::CLONE_NEWPID | libc::CLONE_NEWNET | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS,
            )
        } as libc::c_long,
        Step::Namespaces,
    )?;
    // SAFETY: fastenv-ns is single-threaded.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err((Step::Fork, errno()));
    }
    if child == 0 {
        let code = pid_one(spec, status_fd, ctx);
        unsafe { libc::_exit(code) };
    }
    unsafe { libc::close(status_fd) };
    if spec.barrier {
        unsafe { libc::close(BARRIER_FD) };
    }
    if ctx.policy.is_some() {
        unsafe { libc::close(ORDER_FD) };
    }
    let _ = set_no_new_privs();
    let _ = drop_all_capabilities();
    Ok(exit_code(wait_for(child)))
}

/// Entry point of the fastenv-ns binary. `args` excludes argv[0].
/// `is_static` is the binary crate's own `cfg!(target_feature =
/// "crt-static")`: the static flag applies to the final binary only, so the
/// library cannot see it.
pub fn launcher_main(args: &[std::ffi::OsString], is_static: bool) -> i32 {
    let status_fd = if unsafe { libc::fcntl(STATUS_FD, libc::F_GETFD) } >= 0 {
        STATUS_FD
    } else {
        2
    };
    match args.first().and_then(|a| a.to_str()) {
        Some("probe") => {
            if !is_static {
                println!("refused {} {}", Step::NotStatic as u8, libc::ENOEXEC);
                return 3;
            }
            match probe() {
                Ok(()) => {
                    println!("ok");
                    0
                }
                Err((step, e)) => {
                    println!("refused {} {}", step as u8, e);
                    3
                }
            }
        }
        Some("features") => {
            println!("{FEATURES}");
            0
        }
        Some("run") => {
            let (subordinate, rest_args) = subid::take_flag(&args[1..]);
            if subordinate {
                // Refuse before any job starts. The default one-to-one mode never reaches here.
                return match subid::probe(&subid::Env::host()) {
                    Err(missing) => {
                        eprintln!("{}", subid::refusal_message(&missing));
                        subid::REFUSED_EXIT
                    }
                    Ok(s) => {
                        eprintln!("{}", subid::not_wired_message(&s));
                        subid::REFUSED_EXIT
                    }
                };
            }
            let parsed = nest::Policy::split_args(&rest_args)
                .and_then(|(policy, rest)| RunSpec::parse(&rest).map(|spec| (policy, spec)));
            match parsed {
                Ok((policy, spec)) => run_scope(&spec, status_fd, is_static, policy.as_ref()),
                Err(msg) => {
                    eprintln!("fastenv-ns: {msg}");
                    2
                }
            }
        }
        _ => {
            eprintln!("usage: fastenv-ns probe | fastenv-ns features | fastenv-ns run --root DIR [--overlay-lower DIR... --overlay-upper DIR --overlay-work DIR] [--bind SRC DST ro|rw]... [--cgroup DIR] [--map-user UID:GID] [--subordinate-uid] [--barrier] [--nest-* ...] [--cwd DIR] -- CMD...");
            2
        }
    }
}

/// Parse a `fastenv-ns probe` stdout line.
pub fn parse_probe_line(line: &str) -> Option<Result<(), Failure>> {
    let line = line.trim();
    if line == "ok" {
        return Some(Ok(()));
    }
    let mut it = line.strip_prefix("refused ")?.split(' ');
    let step = Step::from_id(it.next()?.parse().ok()?)?;
    let e = it.next()?.parse().ok()?;
    Some(Err((step, e)))
}

/// Parse a status-fd line ("<step-id> <errno>").
pub fn parse_status_line(line: &str) -> Option<Failure> {
    let mut it = line.trim().split(' ');
    let step = Step::from_id(it.next()?.parse().ok()?)?;
    let e = it.next()?.parse().ok()?;
    Some((step, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_subordinate_uid_mode_never_starts_a_job_in_this_build() {
        // Refused whether the host has the helpers (not wired) or lacks them (named refusal).
        let args: Vec<std::ffi::OsString> =
            ["run", "--root", "/", "--subordinate-uid", "--", "/bin/true"]
                .iter()
                .map(Into::into)
                .collect();
        assert_eq!(launcher_main(&args, true), subid::REFUSED_EXIT);
    }

    #[test]
    fn every_step_round_trips_through_its_id() {
        for s in ALL_STEPS {
            assert_eq!(Step::from_id(*s as u8), Some(*s));
        }
        assert_eq!(Step::from_id(0), None);
    }

    #[test]
    fn grant_steps_and_layer_steps_do_not_overlap() {
        for s in ALL_STEPS {
            assert!(!(s.needs_grant() && s.is_layer()), "{s:?}");
        }
        assert!(Step::UidMapWrite.needs_grant());
        assert!(Step::Seccomp.is_layer());
        assert!(Step::LandlockAbi.is_layer());
    }

    #[test]
    fn run_spec_round_trips_through_its_argv() {
        let spec = RunSpec {
            root: "/r".into(),
            overlay: Some(Overlay {
                lowers: vec!["/d/bases/b/lower".into(), "/d/bases/b/cache/npm".into()],
                upper: "/d/forks/f/upper".into(),
                work: "/d/forks/f/work".into(),
            }),
            binds: vec![
                Bind {
                    source: "/home/u/ws".into(),
                    target: "/workspace".into(),
                    read_only: false,
                },
                Bind {
                    source: "/home/u/cache".into(),
                    target: "/cache".into(),
                    read_only: true,
                },
            ],
            cgroup: Some("/sys/fs/cgroup/x".into()),
            cwd: "/workspace".into(),
            command: vec!["sh".into(), "-c".into(), "echo --root".into()],
            map_user: Some((1000, 1000)),
            barrier: true,
            // The relay table travels on the argv, so a launcher and the
            // agent inside the job read one value.
            relay: Some(crate::relay::AgentSpec {
                endpoints: vec![crate::relay::AgentEndpoint {
                    endpoint: crate::relay::EndpointId::parse_hex(&"ab".repeat(32)).unwrap(),
                    class: crate::relay::Class::Database,
                    listen_port: Some(5432),
                    job_port: None,
                    first_fd: crate::relay::RELAY_FD_BASE,
                    slots: 2,
                    max_buffer_bytes: 64 << 10,
                    max_packet_bytes: None,
                    #[cfg(debug_assertions)]
                    one_job_socket: false,
                }],
            }),
            pinned_root: false,
        };
        let args = spec.to_args();
        assert_eq!(args[0], "run");
        assert_eq!(RunSpec::parse(&args[1..]).unwrap(), spec);
    }

    /// A relay table past the bounds, or one that is not a table at all, is
    /// refused at parse: a launcher never starts an agent it cannot bound.
    #[test]
    fn a_relay_table_is_bounded_at_parse() {
        let a = |v: &[&str]| {
            v.iter()
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        assert!(RunSpec::parse(&a(&["--root", "/r", "--relay", "{}", "--", "x"])).is_err());
        assert!(RunSpec::parse(&a(&["--root", "/r", "--relay", "nope", "--", "x"])).is_err());
        let row = |slots: u32| crate::relay::AgentEndpoint {
            endpoint: crate::relay::EndpointId::parse_hex(&"cd".repeat(32)).unwrap(),
            class: crate::relay::Class::Queue,
            listen_port: Some(5001),
            job_port: None,
            first_fd: crate::relay::RELAY_FD_BASE,
            slots,
            max_buffer_bytes: 4096,
            max_packet_bytes: None,
            #[cfg(debug_assertions)]
            one_job_socket: false,
        };
        let too_many = crate::relay::AgentSpec {
            endpoints: vec![row(crate::relay::MAX_SLOTS_PER_GRANT + 1)],
        };
        let args = a(&["--root", "/r", "--relay", &too_many.to_arg(), "--", "x"]);
        assert!(
            RunSpec::parse(&args).is_err(),
            "the pair bound holds at parse"
        );
        let ok = crate::relay::AgentSpec {
            endpoints: vec![row(1)],
        };
        let args = a(&["--root", "/r", "--relay", &ok.to_arg(), "--", "x"]);
        assert_eq!(RunSpec::parse(&args).unwrap().relay, Some(ok));
    }

    #[test]
    fn run_spec_refuses_relative_paths_and_a_missing_command() {
        let a = |v: &[&str]| {
            v.iter()
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        assert!(RunSpec::parse(&a(&["--root", "rel", "--", "true"])).is_err());
        assert!(RunSpec::parse(&a(&["--root", "/r", "--"])).is_err());
        assert!(
            RunSpec::parse(&a(&["--root", "/r", "--bind", "/a", "/b", "rx", "--", "x"])).is_err()
        );
    }

    /// A partial overlay, or an overlay path that could split or escape the
    /// mount data, is refused before any namespace exists.
    #[test]
    fn run_spec_refuses_a_partial_overlay_and_separators_in_its_paths() {
        let a = |v: &[&str]| {
            v.iter()
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        let full = |lower: &str, upper: &str| {
            a(&[
                "--root",
                "/r",
                "--overlay-lower",
                lower,
                "--overlay-upper",
                upper,
                "--overlay-work",
                "/w",
                "--",
                "true",
            ])
        };
        assert!(RunSpec::parse(&full("/l", "/u")).unwrap().overlay.is_some());
        let partial = a(&["--root", "/r", "--overlay-upper", "/u", "--", "true"]);
        assert!(RunSpec::parse(&partial)
            .unwrap_err()
            .contains("--overlay-lower"));
        let no_lower = a(&[
            "--root",
            "/r",
            "--overlay-upper",
            "/u",
            "--overlay-work",
            "/w",
            "--",
            "true",
        ]);
        assert!(RunSpec::parse(&no_lower).is_err());
        for bad in ["/l,upperdir=/host", "/a:/host", "/l\\,x"] {
            let err = RunSpec::parse(&full(bad, "/u")).unwrap_err();
            assert!(err.contains("overlay path"), "{bad}: {err}");
            let err = RunSpec::parse(&full("/l", bad)).unwrap_err();
            assert!(err.contains("overlay path"), "{bad}: {err}");
        }
    }

    #[test]
    fn overlay_mount_data_lists_lowers_topmost_first_with_userxattr() {
        let o = Overlay {
            lowers: vec!["/b/lower".into(), "/b/cache/npm".into()],
            upper: "/f/upper".into(),
            work: "/f/work".into(),
        };
        assert_eq!(
            o.mount_data(),
            "lowerdir=/b/lower:/b/cache/npm,upperdir=/f/upper,workdir=/f/work,userxattr"
        );
    }

    #[test]
    fn probe_and_status_lines_parse() {
        assert_eq!(parse_probe_line("ok\n"), Some(Ok(())));
        assert_eq!(
            parse_probe_line(&format!("refused {} 1", Step::UidMapWrite as u8)),
            Some(Err((Step::UidMapWrite, libc::EPERM)))
        );
        assert_eq!(parse_probe_line("garbage"), None);
        assert_eq!(
            parse_status_line(&format!("{} 2\n", Step::BindMount as u8)),
            Some((Step::BindMount, libc::ENOENT))
        );
    }

    #[test]
    fn require_under_creates_nothing_and_refuses_a_missing_or_linked_mount_point() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("have")).unwrap();
        std::os::unix::fs::symlink("/usr", root.path().join("escape")).unwrap();
        std::fs::write(root.path().join("afile"), b"x").unwrap();
        assert!(require_under(root.path(), Path::new("/have"), false).is_ok());
        assert_eq!(
            require_under(root.path(), Path::new("/missing"), false).unwrap_err(),
            (Step::BindMount, libc::ENOENT)
        );
        assert!(
            !root.path().join("missing").exists(),
            "a pinned tree is never written"
        );
        assert_eq!(
            require_under(root.path(), Path::new("/escape/x"), false).unwrap_err(),
            (Step::BindMount, libc::ELOOP)
        );
        assert_eq!(
            require_under(root.path(), Path::new("/afile"), false).unwrap_err(),
            (Step::BindMount, libc::ENOTDIR)
        );
        assert!(require_under(root.path(), Path::new("/afile"), true).is_ok());
        assert_eq!(
            require_under(root.path(), Path::new("/a/../b"), false)
                .unwrap_err()
                .1,
            libc::EINVAL
        );
    }

    #[test]
    fn a_pinned_root_round_trips_through_the_argv_and_the_build_lists_the_feature() {
        let a = |v: &[&str]| {
            v.iter()
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        let spec = RunSpec::parse(&a(&["--root", "/r", "--pinned-root", "--", "true"])).unwrap();
        assert!(spec.pinned_root);
        let again = RunSpec::parse(&spec.to_args()[1..]).unwrap();
        assert!(again.pinned_root);
        let plain = RunSpec::parse(&a(&["--root", "/r", "--", "true"])).unwrap();
        assert!(!plain.pinned_root);
        assert!(!plain.to_args().iter().any(|x| x == "--pinned-root"));
        assert!(FEATURES.split_whitespace().any(|f| f == "pinned-root"));
        let both = RunSpec::parse(&a(&[
            "--root",
            "/r",
            "--pinned-root",
            "--overlay-lower",
            "/l",
            "--overlay-upper",
            "/u",
            "--overlay-work",
            "/w",
            "--",
            "true",
        ]));
        assert!(both.unwrap_err().contains("overlay"));
    }

    #[test]
    fn ensure_under_refuses_a_symlink_out_of_the_root() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc", root.path().join("escape")).unwrap();
        let err = ensure_under(root.path(), Path::new("/escape/x"), false).unwrap_err();
        assert_eq!(err, (Step::BindMount, libc::ELOOP));
        let err = ensure_under(root.path(), Path::new("/a/../b"), false).unwrap_err();
        assert_eq!(err.0, Step::BindMount);
        let made = ensure_under(root.path(), Path::new("/work/space"), false).unwrap();
        assert!(made.is_dir());
    }

    #[test]
    fn a_dynamic_build_refuses_to_set_up() {
        let spec = RunSpec {
            root: "/".into(),
            overlay: None,
            binds: vec![],
            cgroup: None,
            cwd: "/".into(),
            command: vec!["true".into()],
            map_user: None,
            barrier: false,
            relay: None,
            pinned_root: false,
        };
        assert_eq!(
            setup_and_fork(&spec, -1, false).unwrap_err(),
            (Step::NotStatic, libc::ENOEXEC)
        );
    }

    /// A zero image uid or gid is refused at parse, and a spec built in code
    /// with one is refused before any namespace exists (no root core).
    #[test]
    fn a_root_image_identity_is_refused_at_parse_and_before_setup() {
        let a = |v: &[&str]| {
            v.iter()
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        for bad in ["0:1000", "1000:0", "0:0", "1000", "x:1", "1:-1"] {
            let r = RunSpec::parse(&a(&["--root", "/r", "--map-user", bad, "--", "true"]));
            assert!(r.is_err(), "{bad} was accepted");
        }
        let ok = RunSpec::parse(&a(&["--root", "/r", "--map-user", "70:71", "--", "true"]));
        assert_eq!(ok.unwrap().map_user, Some((70, 71)));
        assert!(parse_map_user("0:5").unwrap_err().contains("maps root"));
        let spec = RunSpec {
            root: "/".into(),
            overlay: None,
            binds: vec![],
            cgroup: None,
            cwd: "/".into(),
            command: vec!["true".into()],
            map_user: Some((0, 1000)),
            barrier: false,
            relay: None,
            pinned_root: false,
        };
        assert_eq!(
            setup_and_fork(&spec, -1, true).unwrap_err(),
            (Step::RootUid, libc::EPERM)
        );
    }

    /// The map lines write the image id inside and the invoking id outside,
    /// a range of one.
    #[test]
    fn the_id_map_maps_one_image_identity_to_the_invoking_one() {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let m = IdMaps::for_user(Some((70, 71)));
        assert_eq!(m.uid_line, format!("70 {uid} 1\n").into_bytes());
        assert_eq!(m.gid_line, format!("71 {gid} 1\n").into_bytes());
        let m = IdMaps::current();
        assert_eq!(m.uid_line, format!("{uid} {uid} 1\n").into_bytes());
    }

    #[test]
    fn the_barrier_step_is_neither_a_grant_step_nor_a_layer() {
        assert!(!Step::Barrier.needs_grant());
        assert!(!Step::Barrier.is_layer());
        assert_eq!(Step::Barrier.name(), "prepare barrier");
        assert_eq!(
            parse_status_line(&format!("{} {}", Step::Barrier as u8, libc::ECANCELED)),
            Some((Step::Barrier, libc::ECANCELED))
        );
        assert_eq!(parse_status_line(PREPARED_LINE), None);
    }

    #[test]
    fn the_layer_check_passes_or_names_a_layer() {
        match layer_check() {
            Ok(()) => {}
            Err((step, _)) => assert!(step.is_layer(), "{step:?}"),
        }
    }

    #[test]
    fn tracer_pid_reads_the_status_field() {
        let status = b"Name:\tfastenv-ns\nState:\tR (running)\nTracerPid:\t0\nUid:\t1000\n";
        assert_eq!(tracer_pid(status), Some(0));
        assert_eq!(
            tracer_pid(b"Name:\tx\nTracerPid:\t4242\nUid:\t1\n"),
            Some(4242)
        );
        assert_eq!(tracer_pid(b"TracerPid:\t7"), Some(7));
        // Missing, empty, malformed, or a lookalike field mid-line: no answer,
        // which refuse_if_traced treats as a refusal, never as "not traced".
        assert_eq!(tracer_pid(b"Name:\tx\nUid:\t1\n"), None);
        assert_eq!(tracer_pid(b"TracerPid:\t\n"), None);
        assert_eq!(tracer_pid(b"TracerPid:\t12x\n"), None);
        assert_eq!(tracer_pid(b"XTracerPid:\t0\n"), None);
        assert_eq!(tracer_pid(b"TracerPid:\t99999999999\n"), None);
    }

    #[test]
    fn the_traced_step_is_named_and_is_neither_a_grant_step_nor_a_layer() {
        assert!(!Step::Traced.needs_grant());
        assert!(!Step::Traced.is_layer());
        assert_eq!(Step::Traced.name(), "no ptrace tracer");
    }

    /// Run `f` in a forked child that first makes this process its ptrace
    /// tracer (PTRACE_TRACEME), and return what `f` returned. The tracee asks
    /// for the trace itself, so no Yama scope refuses it, and the child
    /// neither execs nor takes a signal, so it reaches no ptrace-stop and
    /// `in_child`'s wait still reaps it.
    fn in_traced_child(f: impl FnOnce() -> Result<(), Failure>) -> Result<(), Failure> {
        in_child(move || {
            // SAFETY: PTRACE_TRACEME takes no other argument.
            if unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) } != 0 {
                // Named apart from any step `f` can fail at.
                return Err((Step::ProbeChild, errno()));
            }
            f()
        })
    }

    /// Setup's second half, as `enter_user_namespace` runs it: open the map
    /// files while still dumpable, then `write_id_maps_undumpable`. Run in a
    /// forked child, so the fds are that child's own /proc files and its
    /// _exit closes them.
    fn open_then_write_id_maps(maps: &IdMaps) -> Result<(), Failure> {
        let uid_fd = open_wo(c"/proc/self/uid_map", Step::UidMapWrite)?;
        let setgroups_fd = open_wo(c"/proc/self/setgroups", Step::SetgroupsWrite);
        let gid_fd = open_wo(c"/proc/self/gid_map", Step::GidMapWrite);
        write_id_maps_undumpable(maps, uid_fd, setgroups_fd, gid_fd)
    }

    #[test]
    fn an_untraced_process_passes_the_tracer_check() {
        assert_eq!(in_child(refuse_if_traced), Ok(()));
    }

    /// Setup runs the second check after PR_SET_DUMPABLE 0, where this
    /// process's /proc files belong to root (proc(5)). A process still reads
    /// its own status there, so the check refuses a tracer, never the read
    /// itself: the uid_map write of an untraced launcher is not blocked by it.
    #[test]
    fn the_tracer_check_reads_status_when_not_dumpable() {
        let undumpable = || {
            // SAFETY: prctl takes a flag word.
            check(
                unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } as libc::c_long,
                Step::Dumpable,
            )
        };
        assert_eq!(
            in_child(move || undumpable().and_then(|()| refuse_if_traced())),
            Ok(())
        );
        assert_eq!(
            in_traced_child(move || undumpable().and_then(|()| refuse_if_traced())),
            Err((Step::Traced, libc::EPERM))
        );
    }

    /// The second refusal, the one immediately before the uid_map write, is
    /// what catches a tracer that attached after the first check: during the
    /// unshare or the map opens. The first check cannot stand in for it, so
    /// this drives `write_id_maps_undumpable` on its own.
    ///
    /// Neither child is in a new user namespace, so the uid_map it opens
    /// already has an extent and the kernel refuses the write with EPERM
    /// (`map_write` in kernel/user_namespace.c). That is the point: the
    /// untraced child reaches its uid_map write, the traced one is stopped by
    /// name at `no ptrace tracer` before it. Removing the refusal from
    /// `write_id_maps_undumpable` makes the traced child reach the write too,
    /// and this test then fails with (UidMapWrite, EPERM).
    #[test]
    fn the_tracer_refusal_guards_the_uid_map_write() {
        let maps = IdMaps::current();
        assert_eq!(
            in_child(move || open_then_write_id_maps(&maps)),
            Err((Step::UidMapWrite, libc::EPERM))
        );
        let maps = IdMaps::current();
        assert_eq!(
            in_traced_child(move || open_then_write_id_maps(&maps)),
            Err((Step::Traced, libc::EPERM))
        );
    }

    /// The TracerPid refusal: a launcher with a tracer attached is refused by
    /// name before it writes uid_map (G-6 hygiene). Needs no grant: the
    /// refusal comes before the unshare.
    #[test]
    fn a_traced_launcher_is_refused_before_the_uid_map_write() {
        assert_eq!(
            in_traced_child(refuse_if_traced),
            Err((Step::Traced, libc::EPERM))
        );
        let maps = IdMaps::current();
        assert_eq!(
            in_traced_child(move || enter_user_namespace(&maps)),
            Err((Step::Traced, libc::EPERM))
        );
    }

    #[test]
    fn the_grant_check_passes_or_names_a_grant_step() {
        match grant_check() {
            Ok(()) => {}
            Err((step, _)) => assert!(step.needs_grant(), "{step:?}"),
        }
    }
}
