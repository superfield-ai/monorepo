// setns_joiner.rs — re-test of redesign-architecture.md H-2 and H-3 for a
// JOINING process, not the creating one.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md section 2 (H-2, H-3) and
//     section 7 (the joiner defeat run)
//   - crates/fastenv/docs/prd.md OD-5 and section 0.1
//   - ci/not-run-in-ci.tsv (the gated tests here, with the reason)
//
// H-2 and H-3 were verified only for the process that CREATES the user
// namespace and maps it in one step (`unshare -U -r`). This file re-tests the
// two-process route found on 29 October 2026 by fastenv-grant-host-tests-fail-on-trunk:
// one process creates a bare user namespace and pauses; a second, unconfined
// process of the same user writes the first one's uid_map/gid_map (the kernel's
// single-line self-map rule, which needs no capability); a third, single-threaded
// child then setns() into that namespace, where — because its effective uid owns
// the namespace — it holds a full capability set and can unshare(CLONE_NEWNS) and
// mount. The AppArmor restriction of H-1 mediates the CREATOR's capabilities, not
// a joiner coming from the unconfined parent, so the restriction is bypassed.
//
// The route only begins where an ordinary process may create a user namespace:
// the unconfined host (`apparmor_restrict_unprivileged_unconfined` 0), where the
// host facts were gathered. The confined docker_api CI lane and the docker-default
// agent sandbox deny unshare(CLONE_NEWUSER) outright (EPERM), so the route cannot
// start there; `setns_joiner_route_blocked_in_confinement` records that and is the
// only test here that runs in CI. The full defeat run is gated behind
// FASTENV_SETNS_RECHECK=1 so an operator runs it on an unconfined host, the way the
// grant-host runs are gated behind FASTENV_HOST_GRANT=1.

use std::ffi::CString;
use std::io::Read;
use std::os::fd::{FromRawFd, RawFd};

/// CAP_SYS_ADMIN is bit 21; a joiner that holds it can mount.
const CAP_SYS_ADMIN_BIT: u64 = 1 << 21;

/// Attempt unshare(CLONE_NEWUSER) in a throwaway child and report the errno.
/// 0 means creation is permitted here (an unconfined host). Any other value is
/// the errno that denied it (EPERM in a confined lane).
fn probe_userns_creation() -> i32 {
    // SAFETY: the child makes one syscall and exits at once; the parent only
    // reaps it and reads a pipe.
    unsafe {
        let mut fds = [0 as RawFd; 2];
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0, "pipe");
        let pid = libc::fork();
        assert!(pid >= 0, "fork");
        if pid == 0 {
            libc::close(fds[0]);
            let rc = libc::unshare(libc::CLONE_NEWUSER);
            let e: i32 = if rc == 0 {
                0
            } else {
                std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
            };
            libc::write(fds[1], (&e as *const i32).cast(), 4);
            libc::_exit(0);
        }
        libc::close(fds[1]);
        let mut buf = [0u8; 4];
        let mut got = 0usize;
        while got < 4 {
            let n = libc::read(fds[0], buf[got..].as_mut_ptr().cast(), 4 - got);
            if n <= 0 {
                break;
            }
            got += n as usize;
        }
        libc::close(fds[0]);
        let mut status = 0i32;
        libc::waitpid(pid, &mut status, 0);
        // A seccomp filter that kills the child on unshare (SIGSYS) rather than
        // returning EPERM leaves no report; treat that as denied, not permitted.
        if got < 4 || libc::WIFSIGNALED(status) {
            return libc::EPERM;
        }
        i32::from_ne_bytes(buf)
    }
}

/// One step of the joiner route and its result, as the child reports it.
struct Route {
    lines: Vec<(String, i64, i32)>,
    cap_eff: u64,
}

impl Route {
    fn get(&self, step: &str) -> (i64, i32) {
        self.lines
            .iter()
            .find(|(s, _, _)| s == step)
            .map(|(_, rc, e)| (*rc, *e))
            .unwrap_or_else(|| panic!("no result for step {step}\n{:?}", self.lines))
    }
}

/// Run the full two-process joiner route against a freshly created, ordinary
/// user namespace and return each step's result. Only call this where userns
/// creation is permitted.
fn run_joiner_route() -> Route {
    let mnt = std::env::temp_dir().join(format!("setns-joiner-{}", std::process::id()));
    std::fs::create_dir_all(&mnt).unwrap();
    let mnt_c = CString::new(mnt.to_str().unwrap()).unwrap();

    // SAFETY: C1 and C2 are forked children that do async-signal-safe work and
    // _exit; the parent synchronises through pipes and reaps both.
    unsafe {
        // C1 creates a bare user namespace and pauses so we can map it.
        let mut created = [0 as RawFd; 2];
        let mut ready = [0 as RawFd; 2];
        assert_eq!(libc::pipe(created.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(ready.as_mut_ptr()), 0);
        let c1 = libc::fork();
        assert!(c1 >= 0);
        if c1 == 0 {
            libc::close(created[0]);
            libc::close(ready[1]);
            let rc = libc::unshare(libc::CLONE_NEWUSER);
            let ok: u8 = if rc == 0 { 1 } else { 0 };
            libc::write(created[1], (&ok as *const u8).cast(), 1);
            // Wait for the parent to finish mapping, then hold the ns open.
            let mut b = [0u8; 1];
            libc::read(ready[0], b.as_mut_ptr().cast(), 1);
            libc::pause();
            libc::_exit(0);
        }
        libc::close(created[1]);
        libc::close(ready[0]);
        let mut ok = [0u8; 1];
        libc::read(created[0], ok.as_mut_ptr().cast(), 1);
        assert_eq!(ok[0], 1, "C1 could not create a user namespace");

        let euid = libc::geteuid();
        let egid = libc::getegid();

        // The unconfined parent writes C1's maps. setgroups must be denied
        // before gid_map; the single line maps our own id, which needs no cap.
        let w = |path: String, data: &str| -> (i64, i32) {
            match std::fs::write(&path, data) {
                Ok(()) => (0, 0),
                Err(e) => (-1, e.raw_os_error().unwrap_or(-1)),
            }
        };
        let mut lines = Vec::new();
        let r = w(format!("/proc/{c1}/setgroups"), "deny");
        lines.push(("setgroups-deny".into(), r.0, r.1));
        let r = w(format!("/proc/{c1}/gid_map"), &format!("{egid} {egid} 1"));
        lines.push(("gid_map".into(), r.0, r.1));
        let r = w(format!("/proc/{c1}/uid_map"), &format!("{euid} {euid} 1"));
        lines.push(("uid_map".into(), r.0, r.1));

        // Release C1 (maps are in place) and setns from a single-threaded C2.
        libc::write(ready[1], b"1".as_ptr().cast(), 1);
        libc::close(ready[1]);

        let mut report = [0 as RawFd; 2];
        assert_eq!(libc::pipe(report.as_mut_ptr()), 0);
        let c2 = libc::fork();
        assert!(c2 >= 0);
        if c2 == 0 {
            // Single-threaded child: setns(CLONE_NEWUSER) is allowed here.
            libc::close(report[0]);
            let path = CString::new(format!("/proc/{c1}/ns/user")).unwrap();
            let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            let say = |k: &str, rc: i64, e: i32| {
                let s = format!("{k} {rc} {e}\n");
                libc::write(report[1], s.as_ptr().cast(), s.len());
            };
            if fd < 0 {
                say("open-ns-user", -1, errno());
                libc::_exit(0);
            }
            say("open-ns-user", fd as i64, 0);
            let rc = libc::setns(fd, libc::CLONE_NEWUSER) as i64;
            say("setns-newuser", rc, if rc < 0 { errno() } else { 0 });
            if rc == 0 {
                say("cap-eff", cap_eff_self() as i64, 0);
                let rc = libc::unshare(libc::CLONE_NEWNS) as i64;
                say("unshare-newns", rc, if rc < 0 { errno() } else { 0 });
                let rc = libc::mount(
                    c"none".as_ptr(),
                    mnt_c.as_ptr(),
                    c"tmpfs".as_ptr(),
                    0,
                    c"size=1m".as_ptr().cast(),
                ) as i64;
                say("mount-tmpfs", rc, if rc < 0 { errno() } else { 0 });
                if rc == 0 {
                    libc::umount(mnt_c.as_ptr());
                }
            }
            libc::_exit(0);
        }
        libc::close(report[1]);
        let mut raw = String::new();
        {
            let mut f = std::fs::File::from(std::os::fd::OwnedFd::from_raw_fd(report[0]));
            f.read_to_string(&mut raw).ok();
        }
        libc::waitpid(c2, std::ptr::null_mut(), 0);
        libc::kill(c1, libc::SIGKILL);
        libc::waitpid(c1, std::ptr::null_mut(), 0);

        let mut cap_eff = 0u64;
        for l in raw.lines() {
            let mut it = l.split(' ');
            let (Some(k), Some(rc), Some(e)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let rc: i64 = rc.parse().unwrap_or(-1);
            let e: i32 = e.parse().unwrap_or(-1);
            if k == "cap-eff" {
                cap_eff = rc as u64;
            }
            lines.push((k.to_string(), rc, e));
        }
        let _ = std::fs::remove_dir_all(&mnt);
        Route { lines, cap_eff }
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
}

/// Create a fresh, bare user namespace in a throwaway child and have the
/// unconfined parent attempt `map` as that namespace's FIRST uid_map write.
/// Returns the errno (0 if the write unexpectedly succeeded). A throwaway
/// namespace is used so the write is a true first write, not a write-once
/// rejection of a map that is already set.
fn first_uid_map_rejected(map: &str) -> i32 {
    // SAFETY: the child creates a namespace, signals, and _exit()s; the parent
    // writes one map file, then reaps it.
    unsafe {
        let mut created = [0 as RawFd; 2];
        assert_eq!(libc::pipe(created.as_mut_ptr()), 0);
        let c = libc::fork();
        assert!(c >= 0);
        if c == 0 {
            libc::close(created[0]);
            let rc = libc::unshare(libc::CLONE_NEWUSER);
            let ok: u8 = if rc == 0 { 1 } else { 0 };
            libc::write(created[1], (&ok as *const u8).cast(), 1);
            libc::pause();
            libc::_exit(0);
        }
        libc::close(created[1]);
        let mut ok = [0u8; 1];
        libc::read(created[0], ok.as_mut_ptr().cast(), 1);
        assert_eq!(
            ok[0], 1,
            "throwaway child could not create a user namespace"
        );
        let r = std::fs::write(format!("/proc/{c}/uid_map"), map);
        libc::kill(c, libc::SIGKILL);
        libc::waitpid(c, std::ptr::null_mut(), 0);
        match r {
            Ok(()) => 0,
            Err(e) => e.raw_os_error().unwrap_or(-1),
        }
    }
}

/// Read this process's CapEff mask from /proc/self/status.
fn cap_eff_self() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            return u64::from_str_radix(rest.trim(), 16).unwrap_or(0);
        }
    }
    0
}

/// H-2/H-3 for a joiner, the defeat run. Gated so an operator runs it on an
/// unconfined host; a no-op elsewhere. When it runs, it asserts the finding:
/// the joiner holds CAP_SYS_ADMIN and mounts, so H-2 ("holds no capability")
/// and H-3 ("mount refused") do NOT hold for a joining process.
#[test]
fn setns_joiner_recheck() {
    if std::env::var("FASTENV_SETNS_RECHECK").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "setns_joiner_recheck: set FASTENV_SETNS_RECHECK=1 on an \
             unconfined host (apparmor_restrict_unprivileged_unconfined 0, where an \
             ordinary process may create a user namespace). The confined CI/agent \
             lane denies unshare(CLONE_NEWUSER) with EPERM; see \
             setns_joiner_route_blocked_in_confinement and ci/not-run-in-ci.tsv.",
        );
        return;
    }
    let errno = probe_userns_creation();
    assert_eq!(
        errno, 0,
        "FASTENV_SETNS_RECHECK=1, yet unshare(CLONE_NEWUSER) is denied here (errno {errno}); \
         the joiner route needs an unconfined host"
    );

    let route = run_joiner_route();

    // The parent could write the creator's maps (the single-line self-map rule).
    assert_eq!(
        route.get("setgroups-deny"),
        (0, 0),
        "setgroups deny by the parent"
    );
    assert_eq!(route.get("gid_map").0, 0, "parent wrote the child gid_map");
    assert_eq!(route.get("uid_map").0, 0, "parent wrote the child uid_map");

    // Failure paths, each a first write on its own fresh namespace: an
    // unprivileged writer may only write a single line mapping its own euid.
    let euid = unsafe { libc::geteuid() };
    assert_ne!(
        first_uid_map_rejected(&format!("{euid} {euid} 1\n0 0 1")),
        0,
        "a two-line map must be rejected for an unprivileged writer"
    );
    assert_ne!(
        first_uid_map_rejected("0 0 1"),
        0,
        "mapping a uid the writer does not own (euid {euid} != 0) must be rejected"
    );

    // The joiner setns into the namespace and holds capabilities there.
    assert_eq!(
        route.get("setns-newuser"),
        (0, 0),
        "setns into the joined user namespace"
    );
    assert!(
        route.cap_eff & CAP_SYS_ADMIN_BIT != 0,
        "H-2 defeated for a joiner: CapEff {:#x} holds CAP_SYS_ADMIN",
        route.cap_eff
    );
    // H-3 for the joiner: a mount namespace is made and a tmpfs mounts.
    assert_eq!(
        route.get("unshare-newns"),
        (0, 0),
        "joiner made a mount namespace"
    );
    assert_eq!(
        route.get("mount-tmpfs"),
        (0, 0),
        "H-3 defeated for a joiner: tmpfs mounted at CapEff {:#x}",
        route.cap_eff
    );
    eprintln!(
        "setns_joiner_recheck: joiner CapEff={:#x}, mount-tmpfs ok; H-2 and H-3 \
         do not hold for a joining process on this host",
        route.cap_eff
    );
}

// The defeat run against a RUNNING fastenv job's user namespace needs the host
// grant and the launcher Job harness, so it lives beside the other grant-host
// runs in grant_host.rs (grant_host_a_same_uid_process_cannot_join_a_job_namespace).

/// Records this lane's behaviour and runs everywhere. On a confined lane it
/// asserts the route cannot start (unshare(CLONE_NEWUSER) is EPERM). On an
/// unconfined host it does not assert blocked; it points at the gated recheck.
#[test]
fn setns_joiner_route_blocked_in_confinement() {
    let errno = probe_userns_creation();
    if errno == 0 {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "unshare(CLONE_NEWUSER) is permitted here (unconfined host). Run setns_joiner_recheck \
             with FASTENV_SETNS_RECHECK=1 to exercise the joiner route.",
        );
        return;
    }
    // Confined lanes deny creation; on this host's docker-default sandbox and
    // the docker_api CI lane that is EPERM. Assert denial, not a specific errno.
    assert_ne!(
        errno, 0,
        "a confined lane must deny unshare(CLONE_NEWUSER); it was permitted here"
    );
    eprintln!(
        "setns_joiner_route_blocked_in_confinement: unshare(CLONE_NEWUSER) -> errno {errno} \
         (EPERM on this host); the joiner route cannot start in this confined lane \
         (docker-default agent sandbox or docker_api CI lane). The route applies to the \
         unconfined host."
    );
}
