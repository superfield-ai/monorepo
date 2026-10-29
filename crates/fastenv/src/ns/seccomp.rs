// ns/seccomp.rs — the seccomp denylist a fastenv job runs under (I-5).
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 3, I-5
//   - crates/fastenv/docs/rootless-design.md evidence 2 and 3 (the spike filter)
//
// The filter is hygiene inside the namespaces, never an isolation tier on its
// own. It is a denylist so cargo, rustc, the linker, git, and a shell run
// unchanged. It kills the process on a foreign architecture or the x32 ABI,
// returns EPERM for the mount, namespace, BPF, io_uring, keyring,
// userfaultfd, pidfd_getfd, and process_vm calls, EPERM for clone(2) with any
// CLONE_NEW* flag, and ENOSYS for clone3 so libc falls back to clone(2),
// whose flags the filter can read.
//
// This module builds the program only. Installing it is one prctl call, and it
// shares no code with melt's unprivileged tier (section 6).
//
// Plan: fastenv-defeat-run-i5
// Intent: proof that this filter holds (defeat runs 5 and 5a), with positive controls outside the
//         filter and a defeat run that drops one restriction.
// Approach: `ns::i5_run` installs these programs in a real payload, makes each prohibited call, and
//           records the run; `job_filter_without` below builds the dropped-restriction variant for
//           the controlled fixture. The run's report is checked against
//           `conformance::acceptance::I5_DEFEAT_RUN`, which refuses anything below grant tier.
// Status: the filter is implemented and its payload denials are executed at fixture tier
//         (`ns::i5_run::tests`, and `security_regression.rs` for the denylist contract). The
//         grant-tier run is `crates/fastenv/tests/grant_host.rs`, outstanding on a protected grant
//         runner: no grant host ran it, so no grant-tier proof is claimed.

/// One classic BPF instruction, `struct sock_filter`.
pub type Insn = libc::sock_filter;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_NATIVE: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_NATIVE: u32 = 0xC000_00B7;

/// The x32 ABI marks its syscall numbers with this bit (x86_64 only).
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Every `CLONE_NEW*` flag. CLONE_NEWTIME (0x80) shares its bit with
/// CSIGNAL's range in clone(2), so it is matched through unshare only.
const CLONE_NEW_MASK: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWCGROUP) as u32;

/// Syscalls the job filter answers with EPERM, by name, so a test can name
/// the call it probes.
pub const DENIED: &[(&str, libc::c_long)] = &[
    ("mount", libc::SYS_mount),
    ("umount2", libc::SYS_umount2),
    ("pivot_root", libc::SYS_pivot_root),
    ("chroot", libc::SYS_chroot),
    ("unshare", libc::SYS_unshare),
    ("setns", libc::SYS_setns),
    ("open_tree", libc::SYS_open_tree),
    ("move_mount", libc::SYS_move_mount),
    ("fsopen", libc::SYS_fsopen),
    ("fsconfig", libc::SYS_fsconfig),
    ("fsmount", libc::SYS_fsmount),
    ("fspick", libc::SYS_fspick),
    ("mount_setattr", libc::SYS_mount_setattr),
    ("bpf", libc::SYS_bpf),
    ("io_uring_setup", libc::SYS_io_uring_setup),
    ("io_uring_enter", libc::SYS_io_uring_enter),
    ("io_uring_register", libc::SYS_io_uring_register),
    ("keyctl", libc::SYS_keyctl),
    ("add_key", libc::SYS_add_key),
    ("request_key", libc::SYS_request_key),
    ("userfaultfd", libc::SYS_userfaultfd),
    ("pidfd_getfd", libc::SYS_pidfd_getfd),
    ("process_vm_readv", libc::SYS_process_vm_readv),
    ("process_vm_writev", libc::SYS_process_vm_writev),
];

fn stmt(code: u32, k: u32) -> Insn {
    Insn {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> Insn {
    Insn {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

const LD_W_ABS: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const JEQ_K: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const JGE_K: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const JSET_K: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
const RET_K: u32 = libc::BPF_RET | libc::BPF_K;

const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
/// Offset of the low 32 bits of `args[0]` in `struct seccomp_data`
/// (little-endian on both supported architectures).
const OFF_ARG0: u32 = 16;

/// Build the job filter. The same program is installed by `fastenv probe`,
/// so a host that cannot install it fails the probe (defeat run 9).
pub fn job_filter() -> Vec<Insn> {
    filter_denying(DENIED.iter().map(|(_, nr)| *nr), libc::EPERM, true)
}

/// The job filter with the rule for one syscall number dropped, for the
/// controlled fixture of defeat runs 5 and 5a (`ns::i5_run`). Every other
/// rule, including the clone and clone3 rules, is unchanged, so the run
/// changes one thing at a time.
///
/// `fastenv-ns` never calls this: a job always gets [`job_filter`]. It exists
/// so a run can show whether dropping the restriction exposes the call, and so
/// a denial that survives the drop is attributed to another layer instead of
/// to this filter.
pub fn job_filter_without(dropped: libc::c_long) -> Vec<Insn> {
    filter_denying(
        DENIED.iter().map(|(_, nr)| *nr).filter(|nr| *nr != dropped),
        libc::EPERM,
        true,
    )
}

/// Build a filter that answers each call in `denied` with `errno`. When
/// `job` is true it adds the clone and clone3 rules of the job filter.
///
/// Exposed so a defeat run can install a filter that makes a layer
/// unavailable (for example ENOSYS for landlock_create_ruleset) and assert
/// that the probe refuses.
pub fn filter_denying(
    denied: impl IntoIterator<Item = libc::c_long>,
    errno: i32,
    job: bool,
) -> Vec<Insn> {
    let ret_errno = libc::SECCOMP_RET_ERRNO | (errno as u32 & libc::SECCOMP_RET_DATA);
    let clone_new = job.then_some(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    build(denied, ret_errno, clone_new)
}

/// Syscalls the rootless guardrail kills: the namespace and mount calls that
/// only fastenv-ns may make (crates/fastenv/docs/prd.md RL-2, RL-3).
pub const NAMESPACE_CALLS: &[(&str, libc::c_long)] = &[
    ("mount", libc::SYS_mount),
    ("umount2", libc::SYS_umount2),
    ("pivot_root", libc::SYS_pivot_root),
    ("unshare", libc::SYS_unshare),
    ("setns", libc::SYS_setns),
    ("mknodat", libc::SYS_mknodat),
    ("open_tree", libc::SYS_open_tree),
    ("move_mount", libc::SYS_move_mount),
    ("fsopen", libc::SYS_fsopen),
    ("fsconfig", libc::SYS_fsconfig),
    ("fsmount", libc::SYS_fsmount),
    ("fspick", libc::SYS_fspick),
    ("mount_setattr", libc::SYS_mount_setattr),
    #[cfg(target_arch = "x86_64")]
    ("mknod", libc::SYS_mknod),
];

/// Build the guardrail filter: each of `NAMESPACE_CALLS`, and clone(2) with a
/// `CLONE_NEW*` flag, waits on the user-notification listener, which records
/// the call and kills the caller by SIGSYS. clone3 gets ENOSYS, as in the job
/// filter, so libc falls back to clone(2), whose flags the filter reads.
///
/// The fastenv unit suite outside fastenv-ns runs under it
/// (src/rootless_guardrail.rs). The filter is inherited across fork, so the
/// listener sees a call made by any descendant, even one whose parent would
/// read its death as an ordinary failure.
pub fn namespace_notify_filter() -> Vec<Insn> {
    let notify = libc::SECCOMP_RET_USER_NOTIF;
    build(
        NAMESPACE_CALLS.iter().map(|(_, nr)| *nr),
        notify,
        Some(notify),
    )
}

/// Install `filter` with a user-notification listener and return its fd.
/// `no_new_privs` must already be set.
///
/// Async-signal-safe: one syscall on memory the caller built before fork.
pub fn install_with_listener(filter: &[Insn]) -> Result<i32, i32> {
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr() as *mut Insn,
    };
    // SAFETY: prog points at `filter`, which outlives the call; the kernel
    // copies the program.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &prog as *const libc::sock_fprog,
        )
    };
    if rc >= 0 {
        Ok(rc as i32)
    } else {
        Err(super::errno())
    }
}

/// Build a filter that returns `action` for each call in `denied`. When
/// `clone_new` is set it returns that for clone(2) with a `CLONE_NEW*` flag,
/// and ENOSYS for clone3.
fn build(
    denied: impl IntoIterator<Item = libc::c_long>,
    action: u32,
    clone_new: Option<u32>,
) -> Vec<Insn> {
    let mut f = vec![
        stmt(LD_W_ABS, OFF_ARCH),
        jump(JEQ_K, AUDIT_ARCH_NATIVE, 1, 0),
        stmt(RET_K, libc::SECCOMP_RET_KILL_PROCESS),
        stmt(LD_W_ABS, OFF_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    {
        f.push(jump(JGE_K, X32_SYSCALL_BIT, 0, 1));
        f.push(stmt(RET_K, libc::SECCOMP_RET_KILL_PROCESS));
    }
    for nr in denied {
        f.push(jump(JEQ_K, nr as u32, 0, 1));
        f.push(stmt(RET_K, action));
    }
    if let Some(clone_new) = clone_new {
        let enosys = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
        // clone(2): `clone_new` when flags & CLONE_NEW_MASK, otherwise allow.
        f.push(jump(JEQ_K, libc::SYS_clone as u32, 0, 4));
        f.push(stmt(LD_W_ABS, OFF_ARG0));
        f.push(jump(JSET_K, CLONE_NEW_MASK, 0, 1));
        f.push(stmt(RET_K, clone_new));
        f.push(stmt(RET_K, libc::SECCOMP_RET_ALLOW));
        f.push(jump(JEQ_K, libc::SYS_clone3 as u32, 0, 1));
        f.push(stmt(RET_K, enosys));
    }
    f.push(stmt(RET_K, libc::SECCOMP_RET_ALLOW));
    f
}

/// Install `filter` on the calling thread. `no_new_privs` must already be
/// set. Returns the errno on failure.
///
/// Async-signal-safe: one syscall on memory the caller built before fork.
pub fn install(filter: &[Insn]) -> Result<(), i32> {
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr() as *mut Insn,
    };
    // SAFETY: prog points at `filter`, which outlives the call; the kernel
    // copies the program.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &prog as *const libc::sock_fprog,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(super::errno())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_filter_checks_the_architecture_first_and_ends_in_allow() {
        let f = job_filter();
        assert_eq!(f[0].k, OFF_ARCH);
        assert_eq!(f[1].k, AUDIT_ARCH_NATIVE);
        assert_eq!(f[2].k, libc::SECCOMP_RET_KILL_PROCESS);
        assert_eq!(f.last().unwrap().k, libc::SECCOMP_RET_ALLOW);
        assert!(f.len() < u16::MAX as usize);
    }

    #[test]
    fn every_denied_call_returns_eperm() {
        let f = job_filter();
        for (name, nr) in DENIED {
            let at = f
                .iter()
                .position(|i| i.code as u32 == JEQ_K && i.k == *nr as u32)
                .unwrap_or_else(|| panic!("{name} is not matched by the filter"));
            assert_eq!(
                f[at + 1].k,
                libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
                "{name} must return EPERM"
            );
        }
    }

    #[test]
    fn the_denylist_names_the_calls_the_design_lists() {
        let names: Vec<&str> = DENIED.iter().map(|(n, _)| *n).collect();
        for required in [
            "mount",
            "unshare",
            "setns",
            "bpf",
            "pivot_root",
            "io_uring_setup",
            "keyctl",
            "userfaultfd",
            "pidfd_getfd",
        ] {
            assert!(names.contains(&required), "{required} missing");
        }
    }

    #[test]
    fn clone_with_a_namespace_flag_is_refused_and_clone3_is_enosys() {
        let f = job_filter();
        let at = f
            .iter()
            .position(|i| i.code as u32 == JEQ_K && i.k == libc::SYS_clone as u32)
            .unwrap();
        assert_eq!(f[at + 2].k, CLONE_NEW_MASK);
        assert_eq!(f[at + 3].k, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
        assert_ne!(CLONE_NEW_MASK & libc::CLONE_NEWUSER as u32, 0);
        let c3 = f
            .iter()
            .position(|i| i.code as u32 == JEQ_K && i.k == libc::SYS_clone3 as u32)
            .unwrap();
        assert_eq!(f[c3 + 1].k, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32);
    }

    #[test]
    fn the_guardrail_filter_notifies_every_namespace_call_and_clone_new() {
        let f = namespace_notify_filter();
        for (name, nr) in NAMESPACE_CALLS {
            let at = f
                .iter()
                .position(|i| i.code as u32 == JEQ_K && i.k == *nr as u32)
                .unwrap_or_else(|| panic!("{name} is not matched by the filter"));
            assert_eq!(
                f[at + 1].k,
                libc::SECCOMP_RET_USER_NOTIF,
                "{name} must notify"
            );
        }
        let at = f
            .iter()
            .position(|i| i.code as u32 == JEQ_K && i.k == libc::SYS_clone as u32)
            .unwrap();
        assert_eq!(f[at + 2].k, CLONE_NEW_MASK);
        assert_eq!(f[at + 3].k, libc::SECCOMP_RET_USER_NOTIF);
        assert_eq!(f.last().unwrap().k, libc::SECCOMP_RET_ALLOW);
    }
}
