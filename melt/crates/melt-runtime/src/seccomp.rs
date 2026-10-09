//! The default seccomp filter, compiled to BPF by the bought `seccompiler` crate before `clone`, and installed by
//! the child as its last step before `execve`.
//!
//! Two programs, as moby's default profile behaves for a container without `CAP_SYS_ADMIN`:
//!
//! 1. An allow list. A system call not on it fails with `EPERM`. That includes every call the list never heard of
//!    and every x32 call number, so a new or unusual call is refused, not let through.
//! 2. `clone3` fails with `ENOSYS`. Its flags sit behind a pointer that seccomp cannot read, and `ENOSYS` makes
//!    glibc fall back to `clone`, whose flags the first program checks.
//!
//! The list is in `seccomp_profile.rs`, with its source. See `docs/design/runtime.md`.

use std::collections::BTreeMap;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use crate::error::{Error, Result};
use crate::seccomp_profile::{ALLOW, PERSONALITIES, SOCKET_FAMILIES, SOCKET_FAMILY_BELOW};

/// `CLONE_NEWNS | CLONE_NEWCGROUP | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET`.
/// `clone` is allowed only with none of these bits, as in moby's profile.
pub(crate) const NAMESPACE_FLAGS: u64 = 0x7E02_0000;

/// The two programs, installed in this order.
pub(crate) struct Programs {
    pub allow: BpfProgram,
    pub clone3: BpfProgram,
}

fn bad(e: seccompiler::BackendError) -> Error {
    Error::Invalid(format!("seccomp filter: {e}"))
}

fn arg0(op: SeccompCmpOp, len: SeccompCmpArgLen, value: u64) -> Result<SeccompRule> {
    let c = SeccompCondition::new(0, len, op, value).map_err(bad)?;
    SeccompRule::new(vec![c]).map_err(bad)
}

pub(crate) fn default_programs() -> Result<Programs> {
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|_| {
        Error::Unsupported(format!(
            "no seccomp profile for {}; melt-runtime supports x86_64 and aarch64",
            std::env::consts::ARCH
        ))
    })?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for (_, nr) in ALLOW {
        // An empty rule list matches the call unconditionally.
        rules.insert(*nr, Vec::new());
    }
    let mut socket = vec![arg0(
        SeccompCmpOp::Lt,
        SeccompCmpArgLen::Dword,
        SOCKET_FAMILY_BELOW,
    )?];
    for f in SOCKET_FAMILIES {
        socket.push(arg0(SeccompCmpOp::Eq, SeccompCmpArgLen::Dword, *f)?);
    }
    rules.insert(libc::SYS_socket, socket);
    rules.insert(
        libc::SYS_personality,
        PERSONALITIES
            .iter()
            .map(|p| arg0(SeccompCmpOp::Eq, SeccompCmpArgLen::Dword, *p))
            .collect::<Result<_>>()?,
    );
    rules.insert(
        libc::SYS_clone,
        vec![arg0(
            SeccompCmpOp::MaskedEq(NAMESPACE_FLAGS),
            SeccompCmpArgLen::Qword,
            0,
        )?],
    );
    // Allowed here so that the second program alone decides it.
    rules.insert(libc::SYS_clone3, Vec::new());
    let allow = SeccompFilter::new(
        rules,
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        arch,
    )
    .map_err(bad)?;
    let clone3 = SeccompFilter::new(
        BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
        arch,
    )
    .map_err(bad)?;
    Ok(Programs {
        allow: allow.try_into().map_err(bad)?,
        clone3: clone3.try_into().map_err(bad)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_compiles_and_fits_the_kernel_limit() {
        let p = default_programs().unwrap();
        // BPF_MAXINSNS.
        assert!(p.allow.len() < 4096, "{} instructions", p.allow.len());
        assert!(!p.clone3.is_empty());
    }

    #[test]
    fn dangerous_calls_are_not_on_the_list() {
        for nr in [
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_pivot_root,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_kexec_load,
            libc::SYS_reboot,
            libc::SYS_get_mempolicy,
            libc::SYS_open_tree,
            libc::SYS_move_mount,
            libc::SYS_fsopen,
            libc::SYS_io_uring_setup,
            libc::SYS_userfaultfd,
        ] {
            assert!(
                !ALLOW.iter().any(|(_, n)| *n == nr),
                "system call {nr} must not be allowed"
            );
        }
    }

    #[test]
    fn the_list_numbers_match_libc() {
        // A spot check that the generated numbers are this architecture's.
        for (name, nr) in [
            ("read", libc::SYS_read),
            ("write", libc::SYS_write),
            ("execve", libc::SYS_execve),
            ("openat", libc::SYS_openat),
            ("exit_group", libc::SYS_exit_group),
            ("futex", libc::SYS_futex),
            ("rseq", libc::SYS_rseq),
        ] {
            assert!(
                ALLOW.contains(&(name, nr)),
                "{name} should be allowed as {nr}"
            );
        }
    }
}
