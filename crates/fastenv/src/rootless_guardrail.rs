// rootless_guardrail.rs — the fastenv unit suite under the namespace kill filter.
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md section 0.1 (RL-2 amended, RL-3, N-3)
//   - crates/fastenv/docs/redesign-architecture.md section 3
//
// Only fastenv-ns (src/ns/, src/bin/fastenv-ns.rs) may call mount, unshare,
// setns, pivot_root, mknod, or clone with a CLONE_NEW flag. The test below
// re-runs this unit-test binary with every test outside `ns::` under
// `ns::seccomp::namespace_kill_filter`. A core path that makes one of those
// calls kills the child by SIGSYS, and the test fails.
//
// The source scan in tests/rootless_guardrail.rs catches the call by name.
// This run catches it however it is spelled, including through a dependency.
//
// Limit: the filter kills only the process that makes the call. When core
// code forks a child that makes it, the child dies by SIGSYS and the parent
// sees an ordinary failure. `grant::probe` does this today: with no launcher
// at GRANT_PATH it runs `ns::probe` in a forked child of the fastenv process.
// That path is filed as its own feature (fastenv-probe-without-launcher).
//
// Defeat runs: `a_setns_call_dies_under_the_filter` and
// `a_mount_call_dies_under_the_filter` run an ignored probe under the filter
// and assert SIGSYS.

#[cfg(test)]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Output};

    use crate::ns::seccomp;

    /// Set in the filtered child, so the probes act and the parent tests stop.
    const CHILD_ENV: &str = "FASTENV_SECCOMP_SUITE";

    fn in_child() -> bool {
        std::env::var(CHILD_ENV).as_deref() == Ok("1")
    }

    /// Run this unit-test binary with `args` under the namespace kill filter.
    fn run_filtered(args: &[&str]) -> Output {
        let exe = std::env::current_exe().expect("current_exe");
        let filter = seccomp::namespace_kill_filter();
        let mut cmd = Command::new(exe);
        cmd.args(args).env(CHILD_ENV, "1");
        // SAFETY: the closure runs three syscalls on memory built before fork.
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
                seccomp::install(&filter).map_err(std::io::Error::from_raw_os_error)
            });
        }
        cmd.output().expect("spawn the filtered unit suite")
    }

    fn describe(out: &Output) -> String {
        let tail = |b: &[u8]| {
            let s = String::from_utf8_lossy(b).into_owned();
            let lines: Vec<&str> = s.lines().collect();
            lines[lines.len().saturating_sub(30)..].join("\n")
        };
        format!(
            "status {:?} (signal {:?})\n--- stdout tail\n{}\n--- stderr tail\n{}",
            out.status.code(),
            out.status.signal(),
            tail(&out.stdout),
            tail(&out.stderr)
        )
    }

    #[test]
    fn the_unit_suite_outside_fastenv_ns_passes_under_the_namespace_kill_filter() {
        if in_child() {
            return;
        }
        let out = run_filtered(&["--skip", "ns::", "--skip", "rootless_guardrail::"]);
        assert!(
            out.status.success(),
            "the unit suite failed under the namespace kill filter: {}",
            describe(&out)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let passed: usize = stdout
            .lines()
            .find_map(|l| l.strip_prefix("test result: ok. "))
            .and_then(|r| r.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no test summary from the child: {}", describe(&out)));
        // The lib suite holds about 300 tests. A child that ran a handful
        // proves nothing.
        assert!(passed > 100, "only {passed} tests ran under the filter");
    }

    /// Run one ignored probe under the filter and assert it dies by SIGSYS.
    fn assert_probe_killed(probe: &str) {
        let name = format!("rootless_guardrail::tests::{probe}");
        let out = run_filtered(&["--exact", &name, "--ignored", "--test-threads=1"]);
        assert_eq!(
            out.status.signal(),
            Some(libc::SIGSYS),
            "{probe} must die by SIGSYS under the filter: {}",
            describe(&out)
        );
    }

    #[test]
    fn a_setns_call_dies_under_the_filter() {
        if in_child() {
            return;
        }
        assert_probe_killed("probe_setns");
    }

    #[test]
    fn a_mount_call_dies_under_the_filter() {
        if in_child() {
            return;
        }
        assert_probe_killed("probe_mount");
    }

    // The probes act only in the filtered child. Unfiltered they return, so
    // `--include-ignored` runs stay harmless.

    #[test]
    #[ignore = "defeat probe; run only by a_setns_call_dies_under_the_filter"]
    fn probe_setns() {
        if in_child() {
            // SAFETY: an invalid fd; the filter kills before the kernel reads it.
            unsafe { libc::setns(-1, 0) };
        }
    }

    #[test]
    #[ignore = "defeat probe; run only by a_mount_call_dies_under_the_filter"]
    fn probe_mount() {
        if in_child() {
            // SAFETY: null arguments; the filter kills before the kernel reads them.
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
}
