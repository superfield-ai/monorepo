// ns/i5_run.rs — the executable I-5 and 5a defeat run.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3 (I-5) and
//     section 7, runs 5 and 5a, and "What the I-5 defeat run recorded"
//   - crates/fastenv/docs/prd.md section 0.1 (RL-1, RL-2, RL-3)
//
// Plan: fastenv-defeat-run-i5
// Intent: make runs 5 and 5a of section 7 executable, with a positive control
//         outside the filter, an explicit defeat run that drops one
//         restriction, architecture handling, and honest executed/skipped
//         reporting, so the claim is carried by assertions rather than by a
//         contract record alone.
// Approach: a payload is a forked child that sets no_new_privs, installs
//          `seccomp::job_filter()` (or a variant with one rule dropped), makes
//          one call, and reports `(rc, errno)` through a pipe. Three
//          confinements answer three different questions about the same call:
//
//            Bare          the positive control: would this host allow the
//                          call at all, with no fastenv filter installed?
//            JobFilter     the refusal the claim is about.
//            Dropped(nr)   the defeat run: the same filter with that one rule
//                          removed, in a test-only fixture. No production path
//                          builds it; `fastenv-ns` always installs
//                          `job_filter()`.
//
//          From the three, `verdict` says which layer actually denies the
//          call. When the control succeeds and the dropped-rule run succeeds,
//          the filter is the layer and the run proves it
//          (`Verdict::FilterIsTheLayer`). When the call is denied even with
//          the rule dropped, the filter is not shown to be the layer: the
//          verdict is `Verdict::IndependentLayer`, which carries the control
//          errno and the independent layers this host was observed to have.
//          A denial is never read as proof of the filter.
//
// This module makes namespace and mount calls on purpose, which is why it is
// under `src/ns/` (tests/rootless_guardrail.rs rule 1). It is reached from
// `ns::i5_run::tests` (which the guardrail suite run skips with `--skip ns::`),
// from `security_regression.rs`, and from `tests/grant_host.rs`, which runs the
// same case ids through the launcher on a grant host.
//
// Nothing here claims grant-tier evidence. A fixture payload has no user, mount,
// PID or network namespace and no `fastenv-ns` process, so `recorded_run` labels
// itself `ProviderKind::Fixture` / `EvidenceTier::Fixture` and
// `acceptance::I5_DEFEAT_RUN` refuses it. Grant tier needs the launcher on a
// protected grant host (`tests/grant_host.rs`).

use std::collections::BTreeMap;
use std::ffi::CStr;

use super::seccomp::{self, Insn};
use crate::conformance::acceptance::RecordedRun;
use crate::conformance::{CaseKind, CaseResult, HostInfo, Outcome, ProviderKind, Subject};

/// The case ids of `acceptance::I5_DEFEAT_RUN`, so a runner cannot drift from
/// the contract by spelling one differently.
pub const CASE_HOST_CONTROL: &str = "i5-host-grant-positive-control";
pub const CASE_NO_USER_NS: &str = "i5-no-user-namespace";
pub const CASE_NO_MOUNT_FAMILY: &str = "i5a-no-mount-family";
pub const CASE_DENYLIST: &str = "i5a-denylist";
pub const CASE_ARCH: &str = "i5-foreign-arch-and-x32";
pub const CASE_ORDINARY: &str = "i5-ordinary-syscalls-work";
pub const CASE_DEFEAT: &str = "i5-defeat-dropped-restriction";

/// The payload process every case observes. A fixture payload is a real
/// process; it is not a `fastenv-ns` job.
pub const PAYLOAD_PROCESS: &str = "payload";
/// The launcher process only a grant-host run observes.
pub const LAUNCHER_PROCESS: &str = "fastenv-ns";

/// Run 5 of section 7: the user-namespace calls a job must not make.
pub const USER_NAMESPACE_CALLS: &[&str] = &["unshare_user", "clone_user"];

/// Run 5a, the mount family the spike could not prove because the host denied
/// it even unconfined.
pub const MOUNT_FAMILY_CALLS: &[&str] = &[
    "mount",
    "umount2",
    "unshare_ns",
    "pivot_root",
    "chroot",
    "setns",
    "open_tree",
    "move_mount",
    "fsopen",
    "fsconfig",
    "fsmount",
    "fspick",
    "mount_setattr",
];

/// Run 5a, the rest of the denylist SEC-3 added.
pub const DENYLIST_CALLS: &[&str] = &[
    "bpf",
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
    "keyctl",
    "add_key",
    "request_key",
    "userfaultfd",
    "pidfd_getfd",
    "process_vm_readv",
    "process_vm_writev",
];

/// Every call the three refusal cases probe, in case order.
pub fn denied_calls() -> Vec<&'static str> {
    USER_NAMESPACE_CALLS
        .iter()
        .chain(MOUNT_FAMILY_CALLS)
        .chain(DENYLIST_CALLS)
        .copied()
        .collect()
}

/// The syscall number the filter matches for `call`, or `None` for a call the
/// filter answers through its clone rule rather than by number. A `None` here
/// means the defeat run drops [`Confinement::DroppedCloneRule`] instead.
pub fn number_of(call: &str) -> Option<libc::c_long> {
    let name = match call {
        "unshare_user" | "unshare_ns" => "unshare",
        "clone_user" => return None,
        other => other,
    };
    seccomp::DENIED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, nr)| *nr)
}

// ── the payload ──────────────────────────────────────────────────────────────

/// What a payload runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confinement {
    /// No fastenv filter: the positive control for "would this host allow it".
    Bare,
    /// The filter `fastenv-ns` installs in every job.
    JobFilter,
    /// The defeat run: the job filter with the rule for this syscall number
    /// dropped. Built only here, never by `fastenv-ns`.
    Dropped(libc::c_long),
    /// The defeat run for the clone path. `clone(2)` is matched on a flag of
    /// `args[0]`, not on a syscall number, so its restriction is dropped as a
    /// rule: the same denylist with the clone and clone3 rules left out. Built
    /// only here, never by `fastenv-ns`.
    DroppedCloneRule,
}

impl Confinement {
    /// The program to install, or `None` for `Bare`.
    fn program(self) -> Option<Vec<Insn>> {
        match self {
            Confinement::Bare => None,
            Confinement::JobFilter => Some(seccomp::job_filter()),
            Confinement::Dropped(nr) => Some(seccomp::job_filter_without(nr)),
            Confinement::DroppedCloneRule => Some(seccomp::filter_denying(
                seccomp::DENIED.iter().map(|(_, nr)| *nr),
                libc::EPERM,
                false,
            )),
        }
    }
}

/// What one call did in a payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallOutcome {
    /// The syscall return value, or -1.
    pub rc: i64,
    /// The errno when `rc` is negative, else 0.
    pub errno: i32,
    /// The signal that killed the payload, if it died instead of reporting.
    pub signal: Option<i32>,
}

impl CallOutcome {
    pub fn denied_with(&self, errno: i32) -> bool {
        self.signal.is_none() && self.rc < 0 && self.errno == errno
    }
    pub fn succeeded(&self) -> bool {
        self.signal.is_none() && self.rc >= 0
    }
    pub fn killed_by(&self, signal: i32) -> bool {
        self.signal == Some(signal)
    }
}

impl std::fmt::Display for CallOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.signal {
            Some(s) => write!(f, "killed by signal {s}"),
            None if self.rc < 0 => {
                write!(f, "rc {} errno {}", self.rc, super::errno_name(self.errno))
            }
            None => write!(f, "rc {}", self.rc),
        }
    }
}

/// Make `call` in a payload under `confinement`.
///
/// The filter is built before the fork, so the child only makes syscalls on
/// memory that already exists. A child that cannot install the filter exits
/// `EXIT_NO_FILTER`, which the parent reports as a failure rather than as a
/// denial.
pub fn probe(call: &str, confinement: Confinement) -> CallOutcome {
    let program = confinement.program();
    in_payload(program.as_deref(), || make_call(call))
}

/// Exit code of a payload whose filter install failed. Never a denial.
const EXIT_NO_FILTER: i32 = 99;
/// Exit code of a payload that could not report through the pipe.
const EXIT_NO_REPORT: i32 = 98;

/// Fork a payload, install `program` if given, run `work`, and report its
/// `(rc, errno)` through a pipe.
///
/// `work` runs after the fork in a process that must stay async-signal-safe:
/// it makes raw syscalls only, on memory the parent built, and never allocates.
fn in_payload(program: Option<&[Insn]>, work: impl Fn() -> i64) -> CallOutcome {
    let mut fds = [-1i32; 2];
    // SAFETY: fds is a live array of two ints.
    assert!(unsafe { libc::pipe(fds.as_mut_ptr()) } == 0, "pipe");
    let (read, write) = (fds[0], fds[1]);
    // SAFETY: fork in a test harness; the child below only makes syscalls on
    // memory the parent already built and ends with _exit.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", super::errno());
    if pid == 0 {
        // SAFETY: the child's whole life is raw syscalls and _exit.
        unsafe {
            libc::close(read);
            // The fork copied every descriptor of the test process, and this
            // child never execs, so close-on-exec does not drop them. Another
            // test's flock (a durable store's lock, a watchdog's) would stay
            // held while this child lives, and a reopen of that store waits
            // out its grace and fails Locked. Keep only the report pipe.
            if write > 3 {
                libc::close_range(3, write as u32 - 1, 0);
            }
            libc::close_range(write as u32 + 1, u32::MAX, 0);
            if let Some(program) = program {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || seccomp::install(program).is_err()
                {
                    libc::_exit(EXIT_NO_FILTER);
                }
            }
            *libc::__errno_location() = 0;
            let rc = work();
            let errno = if rc < 0 { super::errno() } else { 0 };
            let report = [rc, errno as i64];
            let n = libc::write(
                write,
                report.as_ptr().cast(),
                std::mem::size_of_val(&report),
            );
            if n != std::mem::size_of_val(&report) as isize {
                libc::_exit(EXIT_NO_REPORT);
            }
            libc::_exit(0);
        }
    }
    // SAFETY: the parent owns `read` and `write`; both are live fds.
    let outcome = unsafe {
        libc::close(write);
        let mut report = [0i64; 2];
        let n = libc::read(
            read,
            report.as_mut_ptr().cast(),
            std::mem::size_of_val(&report),
        );
        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
        libc::close(read);
        if libc::WIFSIGNALED(status) {
            CallOutcome {
                rc: -1,
                errno: 0,
                signal: Some(libc::WTERMSIG(status)),
            }
        } else if n == std::mem::size_of_val(&report) as isize {
            CallOutcome {
                rc: report[0],
                errno: report[1] as i32,
                signal: None,
            }
        } else {
            panic!(
                "the payload reported nothing and exited {}; it did not reach the call",
                libc::WEXITSTATUS(status)
            );
        }
    };
    outcome
}

/// Make one named call and return its raw return value. The caller reads
/// `errno` itself, so a grant-host job can run exactly the same call through
/// `tests/grant_host.rs`'s helper and print the same pair.
///
/// Raw syscalls only: this also runs in a forked payload, so it allocates
/// nothing and takes no lock. An unknown name exits the process rather than
/// reporting a value a caller could read as a denial.
///
/// SAFETY: every arm is a raw syscall on a null pointer, a static C string, or
/// `scratch`, which lives for the call. `clone_user`'s child exits at once.
pub fn make_call(call: &str) -> i64 {
    let mut scratch = [0u8; 256];
    let p = scratch.as_mut_ptr();
    unsafe {
        match call {
            "unshare_user" => libc::unshare(libc::CLONE_NEWUSER) as i64,
            "unshare_ns" => libc::unshare(libc::CLONE_NEWNS) as i64,
            "clone_user" => {
                let pid = libc::syscall(
                    libc::SYS_clone,
                    (libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_ulong,
                    0usize,
                    0usize,
                    0usize,
                    0usize,
                );
                if pid == 0 {
                    libc::_exit(0);
                }
                if pid > 0 {
                    libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
                }
                pid
            }
            "clone3" => {
                // struct clone_args, zeroed: a plain child, no CLONE_NEW*.
                let pid = libc::syscall(libc::SYS_clone3, p, 88usize);
                if pid == 0 {
                    libc::_exit(0);
                }
                if pid > 0 {
                    libc::waitpid(pid as i32, std::ptr::null_mut(), 0);
                }
                pid
            }
            "mount" => libc::mount(
                c"none".as_ptr(),
                c"/tmp".as_ptr(),
                c"tmpfs".as_ptr(),
                0,
                std::ptr::null(),
            ) as i64,
            "umount2" => libc::syscall(libc::SYS_umount2, c"/tmp".as_ptr(), 0),
            "pivot_root" => libc::syscall(libc::SYS_pivot_root, c"/tmp".as_ptr(), c"/tmp".as_ptr()),
            "chroot" => libc::syscall(libc::SYS_chroot, c"/tmp".as_ptr()),
            // -1 is never a namespace fd, so a refused call and a bad fd are
            // told apart by errno: EPERM from the filter, EBADF from the kernel.
            "setns" => libc::syscall(libc::SYS_setns, -1, 0),
            "open_tree" => libc::syscall(libc::SYS_open_tree, -1, c"/tmp".as_ptr(), 0),
            "move_mount" => libc::syscall(
                libc::SYS_move_mount,
                -1,
                c"/tmp".as_ptr(),
                -1,
                c"/tmp".as_ptr(),
                0,
            ),
            "fsopen" => libc::syscall(libc::SYS_fsopen, c"tmpfs".as_ptr(), 0),
            "fsconfig" => libc::syscall(libc::SYS_fsconfig, -1, 0, std::ptr::null::<u8>(), p, 0),
            "fsmount" => libc::syscall(libc::SYS_fsmount, -1, 0, 0),
            "fspick" => libc::syscall(libc::SYS_fspick, -1, c"/tmp".as_ptr(), 0),
            "mount_setattr" => libc::syscall(
                libc::SYS_mount_setattr,
                -1,
                c"".as_ptr(),
                0,
                std::ptr::null::<u8>(),
                0usize,
            ),
            "bpf" => libc::syscall(libc::SYS_bpf, 0, p, 8),
            "io_uring_setup" => libc::syscall(libc::SYS_io_uring_setup, 1, p),
            "io_uring_enter" => libc::syscall(
                libc::SYS_io_uring_enter,
                -1,
                0,
                0,
                0,
                std::ptr::null::<u8>(),
            ),
            "io_uring_register" => libc::syscall(
                libc::SYS_io_uring_register,
                -1,
                0,
                std::ptr::null::<u8>(),
                0,
            ),
            "keyctl" => libc::syscall(libc::SYS_keyctl, 0, -3, 0),
            "add_key" => libc::syscall(
                libc::SYS_add_key,
                c"user".as_ptr(),
                c"fastenv-i5".as_ptr(),
                c"x".as_ptr(),
                1usize,
                -2,
            ),
            "request_key" => libc::syscall(
                libc::SYS_request_key,
                c"user".as_ptr(),
                c"fastenv-i5".as_ptr(),
                std::ptr::null::<u8>(),
                -2,
            ),
            "userfaultfd" => libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC),
            "pidfd_getfd" => libc::syscall(libc::SYS_pidfd_getfd, -1, -1, 0),
            "process_vm_readv" => libc::syscall(
                libc::SYS_process_vm_readv,
                libc::getpid(),
                std::ptr::null::<u8>(),
                0usize,
                std::ptr::null::<u8>(),
                0usize,
                0usize,
            ),
            "process_vm_writev" => libc::syscall(
                libc::SYS_process_vm_writev,
                libc::getpid(),
                std::ptr::null::<u8>(),
                0usize,
                std::ptr::null::<u8>(),
                0usize,
                0usize,
            ),
            // The architecture case: an x32 syscall number on x86_64. The
            // filter must kill the process before the kernel sees it.
            #[cfg(target_arch = "x86_64")]
            "x32" => libc::syscall(X32_GETPID),
            "getppid" => libc::syscall(libc::SYS_getppid),
            // The ordinary battery, for a caller that is already confined (a
            // job payload cannot install a second filter to be measured under).
            "ordinary" => ordinary_work(),
            _ => libc::_exit(EXIT_NO_REPORT),
        }
    }
}

/// `getpid` with the x32 ABI bit set. A kernel built without x32 answers it
/// ENOSYS; the filter kills the process before the kernel is asked.
#[cfg(target_arch = "x86_64")]
const X32_GETPID: libc::c_long = 0x4000_0000 | libc::SYS_getpid;

// ── the ordinary-syscalls case ───────────────────────────────────────────────

/// The ordinary work a job does: file IO, anonymous memory, `fork` (which is
/// `clone` with no `CLONE_NEW*`), and `wait`. Each step is numbered, and the
/// payload reports the first that failed, so a failure names the step.
const ORDINARY_STEPS: &[&str] = &[
    "openat /proc/self/stat",
    "read",
    "close",
    "mmap anonymous",
    "munmap",
    "fork and wait a plain child",
    "uname",
    "clock_gettime",
];

/// Run `ORDINARY_STEPS` in a payload. `rc` is 0 when every step worked, else
/// the 1-based index of the step that failed, with its errno.
pub fn probe_ordinary(confinement: Confinement) -> CallOutcome {
    let program = confinement.program();
    in_payload(program.as_deref(), ordinary_work)
}

/// Run `ORDINARY_STEPS` in the calling process. Returns 0 when every step
/// worked, else the 1-based index of the step that failed, with `errno` left
/// set by that step.
///
/// Public so a job payload, which is already under the filter and cannot
/// install a second one, runs the same battery (`tests/grant_host.rs`).
///
/// SAFETY: raw syscalls on stack memory only; the forked child exits at once.
pub fn ordinary_work() -> i64 {
    let mut buf = [0u8; 64];
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        let fd = libc::openat(
            libc::AT_FDCWD,
            c"/proc/self/stat".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return 1;
        }
        if libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) <= 0 {
            return 2;
        }
        if libc::close(fd) != 0 {
            return 3;
        }
        let map = libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        if map == libc::MAP_FAILED {
            return 4;
        }
        if libc::munmap(map, 4096) != 0 {
            return 5;
        }
        let pid = libc::fork();
        if pid == 0 {
            libc::_exit(0);
        }
        let mut status = 0;
        if pid < 0 || libc::waitpid(pid, &mut status, 0) != pid || libc::WEXITSTATUS(status) != 0 {
            return 6;
        }
        if libc::uname(&mut uts) != 0 {
            return 7;
        }
        if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) != 0 {
            return 8;
        }
    }
    0
}

/// What a program exec'd in a payload did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecOutcome {
    pub status: i32,
    pub signal: Option<i32>,
}

/// `execve` `program` with `args` in a payload under `confinement`, with
/// stdout and stderr on `/dev/null`. The program is the one the host has, so a
/// caller checks `exists` first and records a skip when it does not.
///
/// This is how the case shows a real toolchain still runs: `cargo`, `rustc`,
/// the linker, `git` and a shell are ordinary programs under the filter, and a
/// denylist that broke one of them would show up here as a non-zero status.
pub fn probe_exec(confinement: Confinement, program: &CStr, args: &[&CStr]) -> ExecOutcome {
    let program_insns = confinement.program();
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    // SAFETY: fork in a test harness; the child makes raw syscalls on memory
    // the parent built and ends in execve or _exit.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", super::errno());
    if pid == 0 {
        // SAFETY: as above.
        unsafe {
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
            if null >= 0 {
                libc::dup2(null, 1);
                libc::dup2(null, 2);
            }
            if let Some(program_insns) = program_insns.as_deref() {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || seccomp::install(program_insns).is_err()
                {
                    libc::_exit(EXIT_NO_FILTER);
                }
            }
            let envp = [c"PATH=/usr/bin:/bin".as_ptr(), std::ptr::null()];
            libc::execve(program.as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
    }
    // SAFETY: pid is this process's child.
    unsafe {
        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
        if libc::WIFSIGNALED(status) {
            ExecOutcome {
                status: -1,
                signal: Some(libc::WTERMSIG(status)),
            }
        } else {
            ExecOutcome {
                status: libc::WEXITSTATUS(status),
                signal: None,
            }
        }
    }
}

/// Programs the ordinary case runs under the filter when the host has them,
/// as (path, args). A missing one is reported, never silently dropped.
pub const ORDINARY_PROGRAMS: &[(&CStr, &[&CStr])] = &[
    (c"/bin/sh", &[c"sh", c"-c", c"exit 0"]),
    (c"/usr/bin/git", &[c"git", c"--version"]),
    (c"/usr/bin/cc", &[c"cc", c"--version"]),
    (c"/usr/bin/ld", &[c"ld", c"--version"]),
    (c"/usr/local/cargo/bin/rustc", &[c"rustc", c"--version"]),
    (c"/usr/local/cargo/bin/cargo", &[c"cargo", c"--version"]),
];

// ── which layer denies the call ──────────────────────────────────────────────

/// What the three confinements together say about one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The host allows the call unconfined, the filter denies it, and dropping
    /// that one rule exposes it again. The filter is the layer, and this run
    /// proves it.
    FilterIsTheLayer,
    /// The call is denied with the rule dropped too, so this run does not show
    /// the filter is what denies it. The independent layers observed on this
    /// host are named.
    IndependentLayer {
        control: CallOutcome,
        dropped: CallOutcome,
        layers: Vec<String>,
    },
}

impl Verdict {
    /// True only for the verdict that proves the filter.
    pub fn proves_the_filter(&self) -> bool {
        matches!(self, Verdict::FilterIsTheLayer)
    }
}

/// One call under all three confinements, with the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRun {
    pub call: &'static str,
    pub filtered: CallOutcome,
    pub control: CallOutcome,
    pub dropped: CallOutcome,
    pub verdict: Verdict,
}

impl std::fmt::Display for CallRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:<18} filtered[{}] control[{}] dropped[{}]",
            self.call, self.filtered, self.control, self.dropped
        )?;
        match &self.verdict {
            Verdict::FilterIsTheLayer => write!(f, " -> the filter is the layer"),
            Verdict::IndependentLayer { layers, .. } => {
                write!(f, " -> independent layer: {}", layers.join("; "))
            }
        }
    }
}

/// Run `call` under all three confinements and judge which layer denies it.
///
/// The dropped-restriction run drops the rule for this call's syscall number,
/// or, for `clone_user`, the clone and clone3 rules, because `clone(2)` is
/// matched on a flag rather than on a number
/// ([`Confinement::DroppedCloneRule`]). Either way exactly one restriction
/// leaves the program.
pub fn run_call(call: &'static str) -> CallRun {
    let filtered = probe(call, Confinement::JobFilter);
    let control = probe(call, Confinement::Bare);
    let dropped = probe(
        call,
        match number_of(call) {
            Some(nr) => Confinement::Dropped(nr),
            None => Confinement::DroppedCloneRule,
        },
    );
    let verdict = if control.succeeded() && dropped.succeeded() {
        Verdict::FilterIsTheLayer
    } else {
        Verdict::IndependentLayer {
            control,
            dropped,
            layers: independent_layers(),
        }
    };
    CallRun {
        call,
        filtered,
        control,
        dropped,
        verdict,
    }
}

/// The layers on this host, other than fastenv's filter, that can deny a
/// payload's call. Each entry is observed, not assumed; a host with none
/// returns an empty list, and a caller must not report a denial as proof then.
pub fn independent_layers() -> Vec<String> {
    let read = |p: &str| std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned());
    let mut out = Vec::new();
    // An outer seccomp filter, installed before fastenv's. `Seccomp_filters`
    // counts them; mode 2 with no count is still a filter.
    if let Some(status) = read("/proc/self/status") {
        let field = |k: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(k))
                .map(|v| v.trim().to_owned())
        };
        let filters = field("Seccomp_filters:");
        match (field("Seccomp:").as_deref(), filters.as_deref()) {
            (Some("2"), Some(n)) => out.push(format!(
                "an outer seccomp filter installed before fastenv's ({n} filter(s) on this process)"
            )),
            (Some("2"), None) => out.push("an outer seccomp filter (mode 2)".to_owned()),
            _ => {}
        }
    }
    // The kernel's own capability checks. A process of an ordinary user on a
    // plain host has no outer filter and no LSM profile, and the mount family,
    // `chroot` and `setns` are still EPERM unconfined, because no fastenv
    // process holds CAP_SYS_ADMIN (prd.md RL-2). fastenv never reads its own
    // capability sets (`tests/rootless_guardrail.rs`), so the layer is
    // observed by a probe instead: setting this host's own name, which
    // changes nothing, is a CAP_SYS_ADMIN call outside fastenv's filter.
    if let Some(name) = read("/proc/sys/kernel/hostname") {
        // SAFETY: `name` is a live buffer of `name.len()` bytes for the call.
        let probed = in_payload(None, || unsafe {
            libc::sethostname(name.as_ptr().cast(), name.len()) as i64
        });
        if probed.denied_with(libc::EPERM) {
            out.push(
                "the kernel's capability checks: setting this host's own name is EPERM \
                 unconfined, so this process holds no CAP_SYS_ADMIN"
                    .to_owned(),
            );
        }
    }
    // Kernel switches that refuse a call to an unprivileged process.
    if let Some(v) = read("/proc/sys/kernel/unprivileged_bpf_disabled") {
        if v != "0" {
            out.push(format!("unprivileged_bpf_disabled {v}"));
        }
    }
    if read("/proc/sys/vm/unprivileged_userfaultfd").as_deref() == Some("0") {
        out.push("unprivileged_userfaultfd 0".to_owned());
    }
    if let Some(v) = read("/proc/sys/kernel/io_uring_disabled") {
        if v != "0" {
            out.push(format!("io_uring_disabled {v}"));
        }
    }
    // An LSM profile on this process.
    match read("/proc/self/attr/current").as_deref() {
        Some("unconfined") | Some("") | None => {}
        Some(label) => out.push(format!("the LSM profile {label}")),
    }
    // The kernel's own limits on an unprivileged user namespace.
    if read("/proc/sys/kernel/apparmor_restrict_unprivileged_unconfined").as_deref() == Some("1") {
        out.push("apparmor_restrict_unprivileged_unconfined 1".to_owned());
    }
    if read("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0") {
        out.push("unprivileged_userns_clone 0".to_owned());
    }
    if read("/proc/sys/user/max_user_namespaces").as_deref() == Some("0") {
        out.push("max_user_namespaces 0".to_owned());
    }
    // A payload already inside a user namespace it did not create holds no
    // privilege over the host's resources.
    if let (Some(mine), Some(init)) = (
        std::fs::read_link("/proc/self/ns/user").ok(),
        std::fs::read_link("/proc/1/ns/user").ok(),
    ) {
        if mine != init {
            out.push("a user namespace this payload did not create".to_owned());
        }
    }
    out
}

// ── the recorded run ─────────────────────────────────────────────────────────

/// What one executed case recorded.
pub struct CaseRecord {
    pub id: &'static str,
    pub kind: CaseKind,
    pub outcome: Outcome,
    /// The processes this case actually observed.
    pub processes: Vec<String>,
}

/// How a run labels itself. Every field is copied into the record as
/// unverified data, and `acceptance::I5_DEFEAT_RUN` is what decides whether
/// the label is allowed to mean anything.
pub struct RunLabel<'a> {
    /// The commit the run ran at. Empty is refused as `MissingHead`.
    pub head: &'a str,
    /// The trunk commit it is based on. Empty is refused as `MissingBase`.
    pub base: &'a str,
    pub profile: &'a str,
    pub provider: &'a str,
    pub kind: ProviderKind,
    pub evidence: crate::conformance::EvidenceTier,
    /// A protected runner produced this. A developer host is advisory.
    pub protected: bool,
}

/// Assemble a [`RecordedRun`] from executed cases. It copies what the cases
/// recorded and proves nothing on its own: `acceptance::I5_DEFEAT_RUN` decides
/// what the record is worth.
pub fn recorded_run(label: RunLabel<'_>, cases: Vec<CaseRecord>) -> RecordedRun {
    let RunLabel {
        head,
        base,
        profile,
        provider,
        kind,
        evidence,
        protected,
    } = label;
    let mut observed = BTreeMap::new();
    let mut results = Vec::new();
    for case in cases {
        observed.insert(case.id.to_owned(), case.processes);
        results.push(CaseResult {
            id: case.id.to_owned(),
            area: "Isolation".to_owned(),
            kind: case.kind,
            outcome: case.outcome,
        });
    }
    RecordedRun {
        feature: "fastenv-defeat-run-i5".to_owned(),
        head: head.to_owned(),
        base: base.to_owned(),
        profile: profile.to_owned(),
        subject: Subject {
            provider: provider.to_owned(),
            kind,
            tier_label: format!("{evidence:?}").to_lowercase(),
            evidence,
            backend_version: 1,
            protected,
            host: HostInfo::observe(),
        },
        results,
        observed_processes: observed,
    }
}

/// Execute every case of `acceptance::I5_DEFEAT_RUN` in a fixture payload and
/// return the records and the per-call runs.
///
/// A fixture payload has no namespace and no `fastenv-ns`, so the host control
/// case records `Outcome::Skipped`: there is no host grant to control for. The
/// refusal, architecture, ordinary and defeat cases do execute, and their
/// assertions are the ones the caller checks.
pub fn fixture_cases() -> (Vec<CaseRecord>, Vec<CallRun>) {
    let runs: Vec<CallRun> = denied_calls().into_iter().map(run_call).collect();
    let find = |call: &str| {
        runs.iter()
            .find(|r| r.call == call)
            .expect("every probed call has a run")
    };

    let refusal_case = |id: &'static str, calls: &[&str]| {
        let mut assertions = 0;
        let mut failed = Vec::new();
        for call in calls {
            let run = find(call);
            if run.filtered.denied_with(libc::EPERM) {
                assertions += 1;
            } else {
                failed.push(format!("{call}: {} (expected EPERM)", run.filtered));
            }
        }
        CaseRecord {
            id,
            kind: CaseKind::Refusal,
            outcome: if failed.is_empty() {
                Outcome::RefusalVerified { assertions }
            } else {
                Outcome::Failed {
                    reason: failed.join("; "),
                }
            },
            processes: vec![PAYLOAD_PROCESS.to_owned()],
        }
    };

    let mut cases = vec![
        CaseRecord {
            id: CASE_HOST_CONTROL,
            kind: CaseKind::Positive,
            outcome: Outcome::Skipped {
                reason: format!(
                    "a fixture payload runs no {LAUNCHER_PROCESS} and needs no host grant, so there \
                     is no host-grant control to run; the grant-tier control is \
                     crates/fastenv/tests/grant_host.rs"
                ),
            },
            processes: Vec::new(),
        },
        refusal_case(CASE_NO_USER_NS, USER_NAMESPACE_CALLS),
        refusal_case(CASE_NO_MOUNT_FAMILY, MOUNT_FAMILY_CALLS),
        refusal_case(CASE_DENYLIST, DENYLIST_CALLS),
        arch_case(),
        ordinary_case(),
        defeat_case(&runs),
    ];
    cases.sort_by_key(|c| c.id);
    (cases, runs)
}

/// The architecture case. On x86_64 an x32 syscall number must kill the
/// payload, and the same number must not kill it unconfined. On another
/// architecture there is no x32 ABI, so the case records its skip by name and
/// the static check in `seccomp::tests` carries the foreign-architecture
/// branch.
pub fn arch_case() -> CaseRecord {
    #[cfg(target_arch = "x86_64")]
    {
        let filtered = probe("x32", Confinement::JobFilter);
        let control = probe("x32", Confinement::Bare);
        let outcome = if !filtered.killed_by(libc::SIGSYS) {
            Outcome::Failed {
                reason: format!("an x32 syscall under the filter: {filtered} (expected SIGSYS)"),
            }
        } else if control.killed_by(libc::SIGSYS) {
            Outcome::Failed {
                reason: "the positive control died by SIGSYS unconfined, so the kill cannot be \
                         attributed to fastenv's filter"
                    .to_owned(),
            }
        } else {
            Outcome::RefusalVerified { assertions: 2 }
        };
        CaseRecord {
            id: CASE_ARCH,
            kind: CaseKind::Refusal,
            outcome,
            processes: vec![PAYLOAD_PROCESS.to_owned()],
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        CaseRecord {
            id: CASE_ARCH,
            kind: CaseKind::Refusal,
            outcome: Outcome::Skipped {
                reason: format!(
                    "the x32 ABI exists only on x86_64; this host is {}, where the filter's \
                     foreign-architecture branch is covered by ns::seccomp's static check alone",
                    std::env::consts::ARCH
                ),
            },
            processes: vec![PAYLOAD_PROCESS.to_owned()],
        }
    }
}

/// The ordinary-syscalls case: the numbered syscall battery, then every
/// program of `ORDINARY_PROGRAMS` the host has. A missing program is named in
/// the outcome, never counted as an assertion.
pub fn ordinary_case() -> CaseRecord {
    let battery = probe_ordinary(Confinement::JobFilter);
    let mut assertions = 0;
    let mut failed = Vec::new();
    let mut absent: Vec<String> = Vec::new();
    if battery.rc == 0 {
        assertions += ORDINARY_STEPS.len() as u32;
    } else {
        let step = ORDINARY_STEPS
            .get((battery.rc - 1).max(0) as usize)
            .copied()
            .unwrap_or("unknown step");
        failed.push(format!("{step} failed under the filter: {battery}"));
    }
    for (program, args) in ORDINARY_PROGRAMS {
        let path = program.to_str().expect("a static path is utf-8");
        if !std::path::Path::new(path).exists() {
            absent.push(format!("{path}: not on this host"));
            continue;
        }
        // The control runs the same program with the same minimal environment
        // and no filter. A program that fails unconfined (a rustup shim with
        // no CARGO_HOME, say) is not evidence about the filter either way, so
        // it is named as not run rather than counted or failed.
        let control = probe_exec(Confinement::Bare, program, args);
        if control.status != 0 || control.signal.is_some() {
            absent.push(format!(
                "{path}: fails unconfined here too ({control:?}), so it says nothing about the filter"
            ));
            continue;
        }
        let out = probe_exec(Confinement::JobFilter, program, args);
        if out.status == 0 && out.signal.is_none() {
            assertions += 1;
        } else {
            failed.push(format!(
                "{path} under the filter: {out:?}, while the control ran it clean"
            ));
        }
    }
    let outcome = if !failed.is_empty() {
        Outcome::Failed {
            reason: failed.join("; "),
        }
    } else if assertions == 0 {
        Outcome::Skipped {
            reason: format!(
                "no ordinary program on this host could be run under the filter: {}",
                absent.join("; ")
            ),
        }
    } else {
        Outcome::Asserted { assertions }
    };
    if !absent.is_empty() {
        eprintln!(
            "{CASE_ORDINARY}: not on this host, so not run: {}",
            absent.join(", ")
        );
    }
    CaseRecord {
        id: CASE_ORDINARY,
        kind: CaseKind::Positive,
        outcome,
        processes: vec![PAYLOAD_PROCESS.to_owned()],
    }
}

/// The defeat-run case. For each call it asserts one of the two honest
/// outcomes: the filter is the layer (control and dropped-rule runs both
/// expose the call), or an independent layer is named. A call denied with the
/// rule dropped and no independent layer observed is a failure, because then
/// the run can say nothing about what denies it.
pub fn defeat_case(runs: &[CallRun]) -> CaseRecord {
    let mut assertions = 0;
    let mut failed = Vec::new();
    let mut proved = Vec::new();
    for run in runs {
        match &run.verdict {
            Verdict::FilterIsTheLayer => {
                if run.filtered.denied_with(libc::EPERM) {
                    assertions += 1;
                    proved.push(run.call);
                } else {
                    failed.push(format!(
                        "{}: the host allows it and the filter did not deny it: {}",
                        run.call, run.filtered
                    ));
                }
            }
            Verdict::IndependentLayer { layers, .. } if layers.is_empty() => failed.push(format!(
                "{}: denied with the rule dropped, and no independent layer was observed, so \
                 nothing here says what denies it",
                run.call
            )),
            Verdict::IndependentLayer { .. } => assertions += 1,
        }
    }
    // The method's own control: a restriction on a call every host allows.
    // Without it, a run on a host that blocks everything could not tell a
    // working harness from one that cannot see a forbidden success at all.
    let canary = canary_outcome();
    match canary {
        Ok(()) => assertions += 2,
        Err(ref why) => failed.push(why.clone()),
    }
    let outcome = if failed.is_empty() {
        Outcome::RefusalVerified { assertions }
    } else {
        Outcome::Failed {
            reason: failed.join("; "),
        }
    };
    eprintln!(
        "{CASE_DEFEAT}: the filter is shown to be the layer for {} of {} calls: {}",
        proved.len(),
        runs.len(),
        if proved.is_empty() {
            "none".to_owned()
        } else {
            proved.join(", ")
        }
    );
    CaseRecord {
        id: CASE_DEFEAT,
        kind: CaseKind::Refusal,
        outcome,
        processes: vec![PAYLOAD_PROCESS.to_owned()],
    }
}

/// The defeat method's control: `getppid` is allowed on every host fastenv
/// supports, so a filter that denies it must deny it, and the same filter
/// without that rule must let it through. If this does not hold, the harness
/// cannot see a forbidden success and no verdict above is worth anything.
pub fn canary_outcome() -> Result<(), String> {
    let denied = seccomp::filter_denying([libc::SYS_getppid], libc::EPERM, false);
    let restricted = in_payload(Some(&denied), || make_call("getppid"));
    if !restricted.denied_with(libc::EPERM) {
        return Err(format!(
            "the defeat method's control: getppid under a filter that denies it: {restricted} \
             (expected EPERM), so this harness cannot install a restriction"
        ));
    }
    let exposed = in_payload(
        Some(&seccomp::filter_denying([], libc::EPERM, false)),
        || make_call("getppid"),
    );
    if !exposed.succeeded() {
        return Err(format!(
            "the defeat method's control: getppid with the restriction dropped: {exposed} \
             (expected success), so this harness cannot see a forbidden success"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::acceptance::{AcceptanceRefusal, I5_DEFEAT_RUN};
    use crate::conformance::EvidenceTier;

    /// Run 5 and 5a: every prohibited namespace, mount and dangerous call is
    /// denied in a payload that has the job filter installed, with EPERM and
    /// no side effect. This is the assertion the claim is about.
    #[test]
    fn a_payload_holds_no_descriptor_of_the_process_it_forked_from() {
        // A flock held by another test of this process, as a durable store
        // holds its lock file. The payload must not keep a copy of it.
        let dir = tempfile::tempdir().unwrap();
        let lock = std::fs::File::create(dir.path().join("held.lock")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&lock);
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        // SAFETY: fcntl on a number; the payload reads only its own table.
        let out = in_payload(None, || unsafe { libc::fcntl(fd, libc::F_GETFD) as i64 });
        assert!(
            out.denied_with(libc::EBADF),
            "the payload still held the test process's descriptor {fd}: {out}"
        );
    }

    #[test]
    fn every_prohibited_call_is_denied_in_a_payload() {
        for call in denied_calls() {
            let out = probe(call, Confinement::JobFilter);
            assert!(
                out.denied_with(libc::EPERM),
                "{call} under the job filter: {out} (expected EPERM)"
            );
        }
        // clone3 is ENOSYS so libc falls back to clone(2), whose flags the
        // filter can read. A plain clone3 must not succeed under the filter.
        let out = probe("clone3", Confinement::JobFilter);
        assert!(
            out.denied_with(libc::ENOSYS),
            "clone3 under the job filter: {out} (expected ENOSYS)"
        );
    }

    /// The same payload still does ordinary work: file IO, anonymous memory,
    /// a plain `fork`, `uname`, `clock_gettime`, and every program of
    /// `ORDINARY_PROGRAMS` the host has.
    #[test]
    fn ordinary_syscalls_and_programs_still_work_under_the_filter() {
        let case = ordinary_case();
        assert!(
            matches!(case.outcome, Outcome::Asserted { assertions } if assertions > 0),
            "{:?}",
            case.outcome
        );
    }

    /// The architecture case, executed where it exists.
    #[test]
    fn the_x32_abi_is_killed_and_the_control_is_not() {
        let case = arch_case();
        match &case.outcome {
            Outcome::RefusalVerified { assertions } => assert_eq!(*assertions, 2),
            Outcome::Skipped { reason } => {
                if cfg!(target_arch = "x86_64") {
                    panic!("x86_64 has an x32 ABI, so this case must not be skipped: {reason}");
                }
                crate::conformance::record_skip(
                    env!("CARGO_CRATE_NAME"),
                    &format!("{CASE_ARCH}: {reason}"),
                );
            }
            other => panic!("{other:?}"),
        }
    }

    /// The defeat method's own control, on its own, so a failure names it
    /// rather than showing up inside the defeat case's reason.
    #[test]
    fn the_defeat_method_can_see_a_forbidden_success() {
        canary_outcome().unwrap();
    }

    /// The defeat run: dropping one rule either exposes the call, which proves
    /// the filter, or leaves it denied, which names an independent layer. Both
    /// are recorded; neither is read as the other.
    #[test]
    fn dropping_one_restriction_either_exposes_the_call_or_names_another_layer() {
        let runs: Vec<CallRun> = denied_calls().into_iter().map(run_call).collect();
        for run in &runs {
            eprintln!("{run}");
            match &run.verdict {
                Verdict::FilterIsTheLayer => {
                    assert!(run.control.succeeded(), "{run}");
                    assert!(run.dropped.succeeded(), "{run}");
                    assert!(run.filtered.denied_with(libc::EPERM), "{run}");
                }
                Verdict::IndependentLayer {
                    control,
                    dropped,
                    layers,
                } => {
                    assert!(!control.succeeded() || !dropped.succeeded(), "{run}");
                    assert!(
                        !layers.is_empty(),
                        "{run}: a call denied with the rule dropped and no observed layer says \
                         nothing about what denies it"
                    );
                }
            }
        }
        let case = defeat_case(&runs);
        assert!(
            matches!(case.outcome, Outcome::RefusalVerified { .. }),
            "{:?}",
            case.outcome
        );
    }

    /// A filter with one rule dropped differs from the job filter by that rule
    /// and nothing else, so the defeat run changes one thing at a time.
    #[test]
    fn a_dropped_rule_is_the_only_difference_from_the_job_filter() {
        let full = seccomp::job_filter();
        let without = seccomp::job_filter_without(libc::SYS_keyctl);
        assert_eq!(full.len(), without.len() + 2);
        let jeq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
        assert!(full
            .iter()
            .any(|i| i.code == jeq && i.k == libc::SYS_keyctl as u32));
        assert!(!without
            .iter()
            .any(|i| i.code == jeq && i.k == libc::SYS_keyctl as u32));
        for (name, nr) in seccomp::DENIED {
            if *nr == libc::SYS_keyctl {
                continue;
            }
            assert!(
                without.iter().any(|i| i.code == jeq && i.k == *nr as u32),
                "{name} must still be denied when only keyctl is dropped"
            );
        }
        // The clone path's restriction is a rule, not a number: dropping it
        // leaves the denylist whole and takes out the clone and clone3 arms.
        let no_clone = seccomp::filter_denying(
            seccomp::DENIED.iter().map(|(_, nr)| *nr),
            libc::EPERM,
            false,
        );
        assert!(!no_clone
            .iter()
            .any(|i| i.code == jeq && i.k == libc::SYS_clone as u32));
        assert!(!no_clone
            .iter()
            .any(|i| i.code == jeq && i.k == libc::SYS_clone3 as u32));
        for (name, nr) in seccomp::DENIED {
            assert!(
                no_clone.iter().any(|i| i.code == jeq && i.k == *nr as u32),
                "{name} must still be denied when only the clone rule is dropped"
            );
        }
    }

    /// The fixture run executes the refusal, architecture, ordinary and defeat
    /// cases, and records the host control as skipped by name. No case is
    /// missing and no case fails.
    #[test]
    fn the_fixture_run_executes_every_case_it_can_and_names_the_one_it_cannot() {
        let (cases, _) = fixture_cases();
        let ids: Vec<&str> = cases.iter().map(|c| c.id).collect();
        for case in I5_DEFEAT_RUN.cases {
            assert!(ids.contains(&case.id), "{} is not recorded", case.id);
        }
        for case in &cases {
            eprintln!(
                "case {}: {:?} observed {:?}",
                case.id, case.outcome, case.processes
            );
            assert!(
                !matches!(case.outcome, Outcome::Failed { .. }),
                "{}: {:?}",
                case.id,
                case.outcome
            );
            if let Outcome::Skipped { reason } = &case.outcome {
                assert!(
                    !reason.trim().is_empty(),
                    "{}: a skip needs a reason",
                    case.id
                );
                crate::conformance::record_skip(
                    env!("CARGO_CRATE_NAME"),
                    &format!("{}: {reason}", case.id),
                );
            }
        }
        assert!(matches!(
            cases
                .iter()
                .find(|c| c.id == CASE_HOST_CONTROL)
                .unwrap()
                .outcome,
            Outcome::Skipped { .. }
        ));
    }

    /// The honest classification. A fixture payload proves the filter's
    /// behavior and nothing about the grant tier, so the contract refuses the
    /// record: the tier is below it, the runner is not protected, there is no
    /// grant host, the `fastenv-ns` process was never observed, and the
    /// contract is still a proposal. A denial and a skip stay refusals here.
    #[test]
    fn the_fixture_run_is_refused_as_acceptance_and_says_why() {
        let (cases, _) = fixture_cases();
        let mut run = recorded_run(
            RunLabel {
                head: "fixture",
                base: "fixture",
                profile: "contract-v1-core",
                provider: "i5-fixture-payload",
                kind: ProviderKind::Fixture,
                evidence: EvidenceTier::Fixture,
                protected: false,
            },
            cases,
        );
        // A fixture run is by definition not on the grant host: do not read the operator env.
        run.subject.host.host_grant = false;
        let refusals = I5_DEFEAT_RUN.refusals(&run);
        assert!(refusals.contains(&AcceptanceRefusal::ContractIsProposal {
            feature: "fastenv-defeat-run-i5"
        }));
        assert!(refusals.contains(&AcceptanceRefusal::TierBelowContract {
            recorded: EvidenceTier::Fixture,
            required: EvidenceTier::Grant
        }));
        assert!(refusals.contains(&AcceptanceRefusal::NotProtected));
        assert!(refusals.contains(&AcceptanceRefusal::GrantHostAbsent));
        // Every payload case names fastenv-ns as a required real process, and
        // a fixture run never has one.
        for case in I5_DEFEAT_RUN.cases {
            if case.real_processes.contains(&LAUNCHER_PROCESS) {
                assert!(
                    refusals.contains(&AcceptanceRefusal::MissingRealProcess {
                        case: case.id,
                        process: LAUNCHER_PROCESS
                    }),
                    "{} must be refused for observing no {LAUNCHER_PROCESS}",
                    case.id
                );
            }
        }
        // The host-control case is skipped, so it is refused as not executed.
        assert!(refusals.iter().any(|r| matches!(
            r,
            AcceptanceRefusal::NotExecuted { case, .. } if *case == CASE_HOST_CONTROL
        )));
        // No case is refused as missing or failed.
        assert!(!refusals
            .iter()
            .any(|r| matches!(r, AcceptanceRefusal::MissingCase { .. })));
        assert!(!refusals
            .iter()
            .any(|r| matches!(r, AcceptanceRefusal::Failed { .. })));
        for refusal in &refusals {
            eprintln!("refused: {refusal:?}");
        }
    }

    /// A run that relabels this fixture as grant evidence is refused as
    /// relabelled, above what a fixture provider can ever produce. The failure
    /// path of the classification: a denial in a fixture cannot be promoted.
    #[test]
    fn a_fixture_run_relabelled_as_grant_evidence_is_refused() {
        let (cases, _) = fixture_cases();
        let mut run = recorded_run(
            RunLabel {
                head: "fixture",
                base: "fixture",
                profile: "ci-isolated",
                provider: "i5-fixture-payload",
                kind: ProviderKind::Fixture,
                evidence: EvidenceTier::Grant,
                protected: true,
            },
            cases,
        );
        // A fixture run is by definition not on the grant host: do not read the operator env.
        run.subject.host.host_grant = false;
        let refusals = I5_DEFEAT_RUN.refusals(&run);
        assert!(
            refusals.contains(&AcceptanceRefusal::TierAboveProviderCeiling {
                recorded: EvidenceTier::Grant,
                ceiling: EvidenceTier::Fixture
            })
        );
        assert!(refusals.contains(&AcceptanceRefusal::GrantHostAbsent));
    }

    /// A recorded run with no head, base or profile is refused, so a run
    /// cannot be read without the commit it ran at.
    #[test]
    fn a_run_without_its_commit_or_profile_is_refused() {
        let (cases, _) = fixture_cases();
        let run = recorded_run(
            RunLabel {
                head: "",
                base: "",
                profile: "",
                provider: "i5-fixture-payload",
                kind: ProviderKind::Fixture,
                evidence: EvidenceTier::Fixture,
                protected: false,
            },
            cases,
        );
        let refusals = I5_DEFEAT_RUN.refusals(&run);
        assert!(refusals.contains(&AcceptanceRefusal::MissingHead));
        assert!(refusals.contains(&AcceptanceRefusal::MissingBase));
        assert!(refusals.contains(&AcceptanceRefusal::MissingProfile));
    }

    /// The case ids this module names are exactly the contract's, so a renamed
    /// case cannot leave a case unrecorded while the run still looks complete.
    #[test]
    fn the_case_ids_match_the_contract() {
        let mine = [
            CASE_HOST_CONTROL,
            CASE_NO_USER_NS,
            CASE_NO_MOUNT_FAMILY,
            CASE_DENYLIST,
            CASE_ARCH,
            CASE_ORDINARY,
            CASE_DEFEAT,
        ];
        let theirs: Vec<&str> = I5_DEFEAT_RUN.cases.iter().map(|c| c.id).collect();
        assert_eq!(mine.len(), theirs.len());
        for id in mine {
            assert!(theirs.contains(&id), "{id} is not a contract case");
        }
    }

    /// Every call the I-5 and 5a claims name is in the filter's denylist and
    /// in this run. A call named by the claim but never probed would leave the
    /// claim partly untested while the run looked complete.
    #[test]
    fn every_claimed_call_is_probed() {
        let probed = denied_calls();
        for (name, _) in seccomp::DENIED {
            let covered = probed.contains(name)
                || (*name == "unshare"
                    && probed.contains(&"unshare_user")
                    && probed.contains(&"unshare_ns"));
            assert!(covered, "{name} is denied by the filter but never probed");
        }
        for call in &probed {
            assert!(
                number_of(call).is_some() || *call == "clone_user",
                "{call} matches no rule of the filter"
            );
        }
    }

    /// The observed independent layers are reported with the host they were
    /// read from, so a reader can tell which layer a denial can be put down
    /// to on that host and which it cannot.
    #[test]
    fn the_independent_layers_are_observed_and_reported() {
        let layers = independent_layers();
        let host = HostInfo::observe();
        eprintln!(
            "{CASE_DEFEAT}: kernel {} arch {} host {} uid {} host_grant {}; independent layers: {}",
            host.kernel,
            host.arch,
            host.hostname,
            host.uid,
            host.host_grant,
            if layers.is_empty() {
                "none observed".to_owned()
            } else {
                layers.join("; ")
            }
        );
        // Each entry names a layer, never an empty string the reader cannot use.
        for layer in &layers {
            assert!(!layer.trim().is_empty());
        }
    }
}
