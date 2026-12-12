// fd_headroom.rs — the open-file limit of `fastenv serve`: the start-up raise of the soft
// RLIMIT_NOFILE to the hard limit, and the headroom check `prepare` makes before it creates any
// descriptor for a job (feature `fastenv-serve-raises-its-file-limit`).
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md, "The open-file limit of fastenv serve"
//   - crates/fastenv/docs/prd.md
//
// A user service manager starts `fastenv serve` with a soft limit of 1024 and a hard limit far
// above it. Each job holds pipes and a socketpair per relay slot, so a few hundred jobs used the
// whole soft limit and `prepare` failed with a bare "Too many open files". Raising the soft limit
// to the hard limit needs no privilege. The headroom check then refuses a job by name, with the
// count, the limit and the need, before the limit is hit.

use std::io;

use serde::{Deserialize, Serialize};

use crate::backend::Refusal;

/// The descriptors one job may take in the server while `prepare` runs, with no relay: the
/// barrier pipe, the launcher's status pipe, the output capture pipe, the job's pidfd, the relay
/// agent's pidfd, the launcher's own spawn pipe, and the cgroup and journal files opened while the
/// job is placed and recorded. Checked against a measured job by
/// `tests/serve_file_limit.rs` (`one_job_gains_no_more_descriptors_than_the_constants`).
pub const FD_NEED_PER_JOB: u64 = 16;

/// The descriptors one relay slot may take in the server: both ends of its setup-time socketpair
/// until the launcher has the job's end, and room for an ingress endpoint's loopback listener and
/// the clone its acceptor thread holds.
pub const FD_NEED_PER_RELAY_SLOT: u64 = 3;

/// The reason name of a prepare refused for want of descriptors.
pub const FD_HEADROOM: &str = "fd-headroom";

/// What the start-up raise did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raised {
    /// The soft limit the process started with.
    pub soft_before: u64,
    /// The hard limit, which the raise never changes.
    pub hard: u64,
    /// The soft limit after the raise.
    pub soft_after: u64,
}

impl Raised {
    /// The one stderr line `fastenv serve` logs at start-up. It names both values.
    pub fn log_line(&self) -> String {
        format!(
            "fastenv serve: open-file limit: soft {} raised to {} (hard {})",
            self.soft_before, self.soft_after, self.hard
        )
    }
}

/// The server's open-file use, as the snapshot reply reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FdUse {
    pub soft_limit: u64,
    pub open: u64,
    pub headroom: u64,
}

fn getrlimit() -> io::Result<libc::rlimit> {
    let mut r = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: r is a valid rlimit buffer.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(r)
}

/// The largest descriptor count the kernel allows a process, for a hard limit of infinity.
fn nr_open() -> u64 {
    std::fs::read_to_string("/proc/sys/fs/nr_open")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1 << 20)
}

/// Raise the soft RLIMIT_NOFILE to the hard limit. The hard limit is never raised, so no
/// privilege is needed. `fastenv serve` calls this once at start-up and logs
/// [`Raised::log_line`].
///
/// Defeat run (debug builds only): with `FASTENV_DEFEAT_NO_FD_LIMIT_RAISE=1` the soft limit is
/// left where it was, as the server did before this feature.
pub fn raise_open_file_limit() -> io::Result<Raised> {
    let r = getrlimit()?;
    let soft_before = r.rlim_cur as u64;
    let hard = r.rlim_max as u64;
    // A hard limit of infinity cannot be the soft limit for descriptors: the kernel caps it at
    // nr_open.
    let target = if r.rlim_max == libc::RLIM_INFINITY {
        nr_open()
    } else {
        hard
    };
    let defeat = cfg!(debug_assertions)
        && std::env::var("FASTENV_DEFEAT_NO_FD_LIMIT_RAISE").as_deref() == Ok("1");
    if defeat || soft_before >= target {
        return Ok(Raised {
            soft_before,
            hard,
            soft_after: soft_before,
        });
    }
    let want = libc::rlimit {
        rlim_cur: target as libc::rlim_t,
        rlim_max: r.rlim_max,
    };
    // SAFETY: want is a valid rlimit; only the soft value changes.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &want) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Raised {
        soft_before,
        hard,
        soft_after: getrlimit()?.rlim_cur as u64,
    })
}

/// The soft RLIMIT_NOFILE of this process.
pub fn soft_limit() -> io::Result<u64> {
    Ok(getrlimit()?.rlim_cur as u64)
}

/// How many descriptors this process holds now. A process already at its limit cannot open
/// `/proc/self/fd` to count: that reads as the limit itself.
pub fn open_count(soft_limit: u64) -> io::Result<u64> {
    match std::fs::read_dir("/proc/self/fd") {
        // The directory handle itself is one entry.
        Ok(dir) => Ok((dir.count() as u64).saturating_sub(1)),
        Err(e) if e.raw_os_error() == Some(libc::EMFILE) => Ok(soft_limit),
        Err(e) => Err(e),
    }
}

/// The server's open count, soft limit and headroom now.
pub fn observe() -> io::Result<FdUse> {
    let soft_limit = soft_limit()?;
    let open = open_count(soft_limit)?;
    Ok(FdUse {
        soft_limit,
        open,
        headroom: soft_limit.saturating_sub(open),
    })
}

/// The descriptors one job with `relay_slots` relay slots may take while it is prepared.
pub fn need(relay_slots: u64) -> u64 {
    FD_NEED_PER_JOB.saturating_add(relay_slots.saturating_mul(FD_NEED_PER_RELAY_SLOT))
}

/// Admit a job when `open + need` is at or below `soft_limit`, and refuse it by name past that.
pub fn admit(open: u64, need: u64, soft_limit: u64) -> Result<(), Refusal> {
    if open.saturating_add(need) <= soft_limit {
        return Ok(());
    }
    Err(Refusal::new(
        "fds",
        &format!(
            "{FD_HEADROOM}: the server holds {open} open files of its soft limit {soft_limit}, \
             and this job needs {need} more; nothing was made for it"
        ),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fd_headroom_admits_at_the_limit_and_refuses_one_past_it() {
        assert!(
            admit(1000, 24, 1024).is_ok(),
            "open plus need equal to the limit"
        );
        assert!(admit(999, 24, 1024).is_ok(), "below the limit");
        let r = admit(1001, 24, 1024).expect_err("one fd past the limit");
        assert!(r.reason.starts_with(FD_HEADROOM), "{r}");
        for named in ["1001", "1024", "24"] {
            assert!(r.reason.contains(named), "the refusal names {named}: {r}");
        }
    }

    #[test]
    fn fd_headroom_need_counts_each_relay_slot() {
        assert_eq!(need(0), FD_NEED_PER_JOB);
        assert_eq!(need(4), FD_NEED_PER_JOB + 4 * FD_NEED_PER_RELAY_SLOT);
        assert_eq!(need(u64::MAX), u64::MAX, "a need saturates, never wraps");
    }

    #[test]
    fn fd_headroom_observes_this_process() {
        let u = observe().expect("observe");
        assert!(u.open > 0 && u.open <= u.soft_limit, "{u:?}");
        assert_eq!(u.headroom, u.soft_limit - u.open);
    }
}
