// rootless_guardrail.rs — the fastenv unit suite under the namespace guardrail filter.
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md section 0.1 (RL-2 amended, RL-3, N-3)
//   - crates/fastenv/docs/redesign-architecture.md section 3
//
// Only fastenv-ns (src/ns/, src/bin/fastenv-ns.rs) may call mount, unshare,
// setns, pivot_root, mknod, or clone with a CLONE_NEW flag. The test below
// re-runs this unit-test binary with every test outside `ns::` under
// `ns::seccomp::namespace_notify_filter`. Each such call waits on a
// user-notification listener held by this test, which records it and kills
// the caller by SIGSYS. Any recorded call fails the test.
//
// The filter is inherited across fork, so the listener sees a call made by
// any descendant. A forked child that dies by SIGSYS while its parent reads
// that as an ordinary failure is still caught.
//
// The source scan in tests/rootless_guardrail.rs catches the call by name.
// This run catches it however it is spelled, including through a dependency.
//
// Defeat runs: `a_setns_call_dies_under_the_filter` and
// `a_mount_call_dies_under_the_filter` run an ignored probe under the filter
// and assert SIGSYS. `a_descendant_unshare_is_caught` runs a probe whose
// forked child calls unshare, and asserts the call is recorded although the
// probe itself passes. By hand, restore `ns::probe()` in place of
// `ns::layer_check()` in `grant::probe_with`, and the suite run fails naming
// unshare.

#[cfg(test)]
#[path = "../tests/support/not_run.rs"]
mod not_run;

#[cfg(test)]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Output};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use crate::ns::seccomp;

    /// What the three defeat runs below need from the host.
    const NEEDS: &str = "a host whose namespace calls reach this filter's listener: an outer \
         seccomp filter, such as a container engine's, answers them with EPERM first";

    /// `unshare(0)` changes nothing, so it fails only where a filter answers it.
    fn namespace_calls_reach_the_kernel() -> bool {
        // SAFETY: no flag, so no namespace changes.
        unsafe { libc::unshare(0) == 0 }
    }

    /// Set in the filtered child, so the probes act and the parent tests stop.
    const CHILD_ENV: &str = "FASTENV_SECCOMP_SUITE";

    /// `_IOWR('!', 0, struct seccomp_notif)`, from linux/seccomp.h.
    const SECCOMP_IOCTL_NOTIF_RECV: libc::c_ulong = 0xC050_2100;
    /// `_IOWR('!', 1, struct seccomp_notif_resp)`, from linux/seccomp.h.
    const SECCOMP_IOCTL_NOTIF_SEND: libc::c_ulong = 0xC018_2101;
    const SECCOMP_USER_NOTIF_FLAG_CONTINUE: libc::c_uint = 1;

    fn in_child() -> bool {
        std::env::var(CHILD_ENV).as_deref() == Ok("1")
    }

    /// A filtered run: the child's output, and each namespace call the
    /// listener saw, from the child or any descendant, as (pid, syscall).
    struct Run {
        out: Output,
        caught: Vec<(u32, i32)>,
    }

    impl Run {
        fn caught_names(&self) -> Vec<String> {
            self.caught
                .iter()
                .map(|&(pid, nr)| {
                    let name = seccomp::NAMESPACE_CALLS
                        .iter()
                        .find(|(_, n)| *n == nr as libc::c_long)
                        .map_or("clone with CLONE_NEW*", |(name, _)| name);
                    format!("pid {pid}: {name}")
                })
                .collect()
        }
    }

    /// Send `fd` over the unix socket `sock`. Async-signal-safe: syscalls on
    /// stack memory only.
    fn send_fd(sock: i32, fd: i32) -> std::io::Result<()> {
        let mut byte = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        let mut buf = [0u64; 4];
        // SAFETY: msg points at iov and buf, both live for the call; the
        // control buffer holds CMSG_SPACE(4) bytes.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = buf.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(4) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(4) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), fd);
            if libc::sendmsg(sock, &msg, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Receive one fd sent by `send_fd`.
    fn recv_fd(sock: i32) -> i32 {
        let mut byte = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        let mut buf = [0u64; 4];
        // SAFETY: as in send_fd.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = buf.as_mut_ptr().cast();
            msg.msg_controllen = std::mem::size_of_val(&buf) as _;
            let n = libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC);
            assert!(n > 0, "recvmsg: {}", std::io::Error::last_os_error());
            let c = libc::CMSG_FIRSTHDR(&msg);
            assert!(!c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS);
            std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<i32>())
        }
    }

    /// Answer the listener until every filtered process is gone, or `stop`
    /// is set and nothing arrives: record each call and kill its caller.
    fn listen(listener: i32, stop: &AtomicBool) -> Vec<(u32, i32)> {
        assert_eq!(std::mem::size_of::<libc::seccomp_notif>(), 80);
        let mut caught = Vec::new();
        loop {
            let mut pfd = libc::pollfd {
                fd: listener,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd.
            let n = unsafe { libc::poll(&mut pfd, 1, 100) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                // SAFETY: the kernel requires a zeroed buffer of this size.
                let mut notif: libc::seccomp_notif = unsafe { std::mem::zeroed() };
                // SAFETY: notif is a valid seccomp_notif.
                let rc =
                    unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_RECV as _, &mut notif) };
                if rc == 0 {
                    let comm = std::fs::read_to_string(format!("/proc/{}/comm", notif.pid))
                        .unwrap_or_default();
                    if comm.trim() == "fastenv-ns" {
                        // fastenv-ns is explicitly permitted to make namespace calls (prd.md RL-2).
                        let mut resp: libc::seccomp_notif_resp = unsafe { std::mem::zeroed() };
                        resp.id = notif.id;
                        resp.flags = SECCOMP_USER_NOTIF_FLAG_CONTINUE;
                        unsafe { libc::ioctl(listener, SECCOMP_IOCTL_NOTIF_SEND as _, &resp) };
                        continue;
                    }
                    caught.push((notif.pid, notif.data.nr));
                    // SAFETY: a signal to the caller, blocked in the call.
                    unsafe { libc::kill(notif.pid as i32, libc::SIGSYS) };
                }
                continue;
            }
            let hup = n > 0 && pfd.revents & libc::POLLHUP != 0;
            if hup || (n == 0 && stop.load(Ordering::SeqCst)) {
                break;
            }
        }
        // SAFETY: the listener is ours.
        unsafe { libc::close(listener) };
        caught
    }

    /// Run this unit-test binary with `args` under the guardrail filter.
    fn run_filtered(args: &[&str]) -> Run {
        let exe = std::env::current_exe().expect("current_exe");
        let filter = seccomp::namespace_notify_filter();
        let mut sv = [0i32; 2];
        // SAFETY: sv is a two-int buffer.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0, "socketpair: {}", std::io::Error::last_os_error());
        let child_end = sv[1];
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env(CHILD_ENV, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // SAFETY: the closure runs syscalls on memory built before fork.
        unsafe {
            cmd.pre_exec(move || {
                // A child killed by SIGSYS would dump core, a second each.
                // A limit of 1, not 0, also stops a core_pattern pipe.
                let no_core = libc::rlimit {
                    rlim_cur: 1,
                    rlim_max: 1,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &no_core) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let listener = seccomp::install_with_listener(&filter)
                    .map_err(std::io::Error::from_raw_os_error)?;
                send_fd(child_end, listener)?;
                libc::close(listener);
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn the filtered unit suite");
        // SAFETY: closing our copy of the child's end.
        unsafe { libc::close(child_end) };
        let listener = recv_fd(sv[0]);
        // SAFETY: the parent's end is done.
        unsafe { libc::close(sv[0]) };
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let listening = std::thread::spawn(move || listen(listener, &stop2));
        let out = child
            .wait_with_output()
            .expect("wait for the filtered suite");
        stop.store(true, Ordering::SeqCst);
        let caught = listening.join().expect("listener thread");
        Run { out, caught }
    }

    fn describe(run: &Run) -> String {
        let out = &run.out;
        let tail = |b: &[u8]| {
            let s = String::from_utf8_lossy(b).into_owned();
            let lines: Vec<&str> = s.lines().collect();
            lines[lines.len().saturating_sub(30)..].join("\n")
        };
        format!(
            "status {:?} (signal {:?})\ncaught {:?}\n--- stdout tail\n{}\n--- stderr tail\n{}",
            out.status.code(),
            out.status.signal(),
            run.caught_names(),
            tail(&out.stdout),
            tail(&out.stderr)
        )
    }

    #[test]
    fn the_unit_suite_outside_fastenv_ns_passes_under_the_namespace_guardrail_filter() {
        if in_child() {
            return;
        }
        let run = run_filtered(&["--skip", "ns::", "--skip", "rootless_guardrail::"]);
        assert!(
            run.caught.is_empty(),
            "a process outside fastenv-ns made a namespace call (prd.md RL-2): {}",
            describe(&run)
        );
        assert!(
            run.out.status.success(),
            "the unit suite failed under the namespace guardrail filter: {}",
            describe(&run)
        );
        let stdout = String::from_utf8_lossy(&run.out.stdout);
        let passed: usize = stdout
            .lines()
            .find_map(|l| l.strip_prefix("test result: ok. "))
            .and_then(|r| r.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no test summary from the child: {}", describe(&run)));
        // The lib suite holds about 300 tests. A child that ran a handful
        // proves nothing.
        assert!(passed > 100, "only {passed} tests ran under the filter");
    }

    fn run_probe(probe: &str) -> Run {
        let name = format!("rootless_guardrail::tests::{probe}");
        run_filtered(&["--exact", &name, "--ignored", "--test-threads=1"])
    }

    /// Run one ignored probe under the filter and assert it dies by SIGSYS.
    fn assert_probe_killed(probe: &str, nr: libc::c_long) {
        let run = run_probe(probe);
        assert_eq!(
            run.out.status.signal(),
            Some(libc::SIGSYS),
            "{probe} must die by SIGSYS under the filter: {}",
            describe(&run)
        );
        assert!(
            run.caught.iter().any(|&(_, n)| n as libc::c_long == nr),
            "{probe}: the listener must record the call: {}",
            describe(&run)
        );
    }

    #[test]
    fn a_setns_call_dies_under_the_filter() {
        if in_child() {
            return;
        }
        crate::not_run_without!(namespace_calls_reach_the_kernel(), NEEDS);
        assert_probe_killed("probe_setns", libc::SYS_setns);
    }

    #[test]
    fn a_mount_call_dies_under_the_filter() {
        if in_child() {
            return;
        }
        crate::not_run_without!(namespace_calls_reach_the_kernel(), NEEDS);
        assert_probe_killed("probe_mount", libc::SYS_mount);
    }

    /// The case a kill filter alone misses: the probe passes, because only
    /// its forked child dies, yet the listener records the call.
    #[test]
    fn a_descendant_unshare_is_caught() {
        if in_child() {
            return;
        }
        crate::not_run_without!(namespace_calls_reach_the_kernel(), NEEDS);
        let run = run_probe("probe_descendant_unshare");
        assert!(
            run.out.status.success(),
            "the probe itself must survive: {}",
            describe(&run)
        );
        assert!(
            run.caught
                .iter()
                .any(|&(_, n)| n as libc::c_long == libc::SYS_unshare),
            "the descendant's unshare must be recorded: {}",
            describe(&run)
        );
    }

    // The probes act only in the filtered child. Unfiltered they return, so
    // `--include-ignored` runs stay harmless.

    #[test]
    #[ignore = "defeat probe; run only by a_setns_call_dies_under_the_filter"]
    fn probe_setns() {
        if in_child() {
            // SAFETY: an invalid fd; the filter stops the call before the kernel reads it.
            unsafe { libc::setns(-1, 0) };
        }
    }

    #[test]
    #[ignore = "defeat probe; run only by a_mount_call_dies_under_the_filter"]
    fn probe_mount() {
        if in_child() {
            // SAFETY: null arguments; the filter stops the call before the kernel reads them.
            unsafe {
                libc::mount(
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                )
            };
        }
    }

    #[test]
    #[ignore = "defeat probe; run only by a_descendant_unshare_is_caught"]
    fn probe_descendant_unshare() {
        if in_child() {
            // SAFETY: the child makes one call and exits; the parent waits.
            unsafe {
                let pid = libc::fork();
                assert!(pid >= 0);
                if pid == 0 {
                    libc::unshare(libc::CLONE_NEWUSER);
                    libc::_exit(0);
                }
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
                assert!(libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGSYS);
            }
        }
    }
}
