// grant_host.rs — the defeat runs of redesign-architecture.md section 7 that
// need the fastenv host grant.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md sections 3 and 7, and
//     "What the first run of these defeat runs on a grant host found"
//   - ci/not-run-in-ci.tsv (each `grant_host_*` test here, with the reason)
//
// Each `grant_host_*` test runs only when FASTENV_HOST_GRANT=1, on a host
// where the operator installed a static fastenv-ns
// (scripts/build-fastenv-ns.sh) at grant::GRANT_PATH with its AppArmor
// profile. Otherwise it prints that it was not run and why, and returns. With
// FASTENV_HOST_GRANT=1 and no working grant, every one of them fails:
// `fastenv probe` must pass first.
//
// The jobs run directly through the launcher at the grant path, in a root
// built from the host's /usr bound read-only. Syscall probes inside a job run
// this test binary again as `grant_host_syscall_helper`, which makes the call
// FASTENV_DEFEAT_CALL names and prints the result. `after_marker` reads that
// result, and `a_helper_result_is_read_from_the_middle_of_libtests_status_line`
// holds it against real libtest output; that one needs no grant, so CI runs
// it and is not in ci/not-run-in-ci.tsv.

use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use fastenv::grant::GRANT_PATH;
use fastenv::ns::{self, Bind, RunSpec, Step};

const REASON: &str = "needs named prerequisites: fastenv-ns at the grant path with its \
                      AppArmor userns profile; owned by the protected profile, set FASTENV_HOST_GRANT=1 on a grant host";

/// True when the grant-host runs should run. Prints "not run" otherwise.
fn grant_host(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        eprintln!("not run: {test}: {REASON}");
        return false;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    true
}

/// A job root: the host's /usr read-only, its merged-usr links, and a
/// read-write workspace.
struct Job {
    _dir: tempfile::TempDir,
    root: PathBuf,
    workspace: PathBuf,
    binds: Vec<Bind>,
}

impl Job {
    fn new() -> Job {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let mut binds = vec![Bind {
            source: "/usr".into(),
            target: "/usr".into(),
            read_only: true,
        }];
        for top in ["bin", "sbin", "lib", "lib32", "lib64"] {
            let host = Path::new("/").join(top);
            match std::fs::read_link(&host) {
                Ok(to) => std::os::unix::fs::symlink(to, root.join(top)).unwrap(),
                Err(_) if host.is_dir() => binds.push(Bind {
                    source: host.clone(),
                    target: host,
                    read_only: true,
                }),
                Err(_) => {}
            }
        }
        // This test binary, for the syscall helper.
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        binds.push(Bind {
            source: exe_dir.clone(),
            target: exe_dir,
            read_only: true,
        });
        binds.push(Bind {
            source: workspace.clone(),
            target: "/workspace".into(),
            read_only: false,
        });
        Job {
            _dir: dir,
            root,
            workspace,
            binds,
        }
    }

    fn spec(&self, command: &[&str]) -> RunSpec {
        RunSpec {
            root: self.root.clone(),
            overlay: None,
            binds: self.binds.clone(),
            cgroup: None,
            cwd: "/workspace".into(),
            command: command.iter().map(|s| s.to_string()).collect(),
            map_user: None,
            barrier: false,
        }
    }

    fn launcher(&self, command: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(GRANT_PATH);
        cmd.args(self.spec(command).to_args())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/tmp");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }

    fn run(&self, command: &[&str], env: &[(&str, &str)]) -> Output {
        self.launcher(command, env).output().unwrap()
    }

    fn sh(&self, script: &str) -> String {
        let out = self.run(&["/bin/sh", "-c", script], &[]);
        assert_ne!(
            out.status.code(),
            Some(ns::SETUP_FAILED),
            "setup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Make `call` inside a job and return (return value, errno).
    fn syscall(&self, call: &str) -> (i64, i32) {
        let exe = std::env::current_exe().unwrap();
        let out = self.run(
            &[
                exe.to_str().unwrap(),
                "--exact",
                "grant_host_syscall_helper",
                "--nocapture",
                "--test-threads=1",
            ],
            &[("FASTENV_DEFEAT_CALL", call)],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = after_marker(&stdout, &format!("CALL {call} ")).unwrap_or_else(|| {
            panic!(
                "helper printed no result for {call}:\n{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        let mut it = line.split(' ');
        (
            it.next().unwrap().parse().unwrap(),
            it.next().unwrap().parse().unwrap(),
        )
    }
}

/// What a helper printed after `marker`, from anywhere on a line of `stdout`.
///
/// Both helpers print through libtest's `--nocapture`, which writes their
/// line on the same line as the "test <name> ... " status it has already
/// printed without a newline, so the marker sits mid-line, not at a line
/// start. `rfind` takes the last match on the line, so the marker cannot be
/// shadowed by an earlier echo of it on the same line.
fn after_marker<'a>(stdout: &'a str, marker: &str) -> Option<&'a str> {
    stdout
        .lines()
        .find_map(|l| l.rfind(marker).map(|i| &l[i + marker.len()..]))
}

/// `after_marker` reads a helper's result from the middle of libtest's status
/// line. This is the defect that made `grant_host_a_job_cannot_nest_a_user_namespace`
/// and `grant_host_the_seccomp_denylist_holds_in_a_job` fail on trunk
/// 47414418: the parser at `crates/fastenv/tests/grant_host.rs:156` there
/// matched a line *prefix* (`l.strip_prefix(&format!("CALL {call} "))`), found
/// nothing, and panicked with "helper printed no result". The fixture below is
/// the literal stdout of
/// `FASTENV_DEFEAT_CALL=keyctl grant_host-<hash> --exact grant_host_syscall_helper --nocapture --test-threads=1`.
/// It needs no grant, so CI runs it.
#[test]
fn a_helper_result_is_read_from_the_middle_of_libtests_status_line() {
    let real = "\nrunning 1 test\ntest grant_host_syscall_helper ... CALL keyctl -1 1\nok\n\n\
                test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 13 filtered out; \
                finished in 0.00s\n\n";
    assert_eq!(after_marker(real, "CALL keyctl "), Some("-1 1"));
    // The trunk parser's line-prefix match is what found nothing here.
    assert!(real.lines().all(|l| !l.starts_with("CALL keyctl ")));
    // The sibling helper prints the same way.
    let sibling = "\nrunning 1 test\ntest grant_host_ptrace_sibling_helper ... \
                   ATTACH 580 0 1\nok\n\n";
    assert_eq!(after_marker(sibling, "ATTACH "), Some("580 0 1"));
    // A helper that printed nothing is reported, not parsed as empty.
    assert_eq!(after_marker("test x ... ok\n", "CALL mount "), None);
    // The last match on a line wins, so an echo of the marker in the command
    // libtest printed cannot shadow the result.
    assert_eq!(
        after_marker("test x ... CALL mount CALL mount -1 1\n", "CALL mount "),
        Some("-1 1")
    );
}

/// Run inside a job by `Job::syscall`. A no-op anywhere else.
#[test]
fn grant_host_syscall_helper() {
    let Ok(call) = std::env::var("FASTENV_DEFEAT_CALL") else {
        return;
    };
    let mut buf = [0u8; 256];
    // SAFETY: each call is a raw syscall on valid, zeroed buffers; a clone
    // that succeeds exits its child at once.
    let rc: i64 = unsafe {
        match call.as_str() {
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
            "mount" => libc::mount(
                c"none".as_ptr(),
                c"/tmp".as_ptr(),
                c"tmpfs".as_ptr(),
                0,
                std::ptr::null(),
            ) as i64,
            "pivot_root" => libc::syscall(libc::SYS_pivot_root, c"/tmp".as_ptr(), c"/tmp".as_ptr()),
            "io_uring_setup" => libc::syscall(libc::SYS_io_uring_setup, 1u32, buf.as_mut_ptr()),
            "keyctl" => libc::syscall(libc::SYS_keyctl, 0i32, -3i32, 0i32),
            "userfaultfd" => libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC),
            "pidfd_getfd" => libc::syscall(libc::SYS_pidfd_getfd, 0i32, 0i32, 0u32),
            // PID 1 of the job's PID namespace is fastenv-ns's reaper. A
            // success is undone at once.
            "ptrace_pid1" => {
                let rc = libc::ptrace(libc::PTRACE_ATTACH, 1, 0, 0) as i64;
                if rc == 0 {
                    libc::waitpid(1, std::ptr::null_mut(), libc::__WALL);
                    libc::ptrace(libc::PTRACE_DETACH, 1, 0, 0);
                }
                rc
            }
            other => panic!("unknown call {other}"),
        }
    };
    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    println!("CALL {call} {rc} {}", if rc < 0 { e } else { 0 });
}

/// The job runs as the invoking uid and gid, mapped one to one, with empty
/// capability sets, no_new_privs, and the seccomp filter (RL-1, RL-2).
#[test]
fn grant_host_job_runs_as_the_user_with_no_capabilities() {
    if !grant_host("grant_host_job_runs_as_the_user_with_no_capabilities") {
        return;
    }
    let job = Job::new();
    let out = job.sh(
        "id -u; id -g; grep -E '^(Cap(Inh|Prm|Eff|Bnd|Amb)|NoNewPrivs|Seccomp):' /proc/self/status; \
         echo pid=$$; hostname",
    );
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], uid.to_string(), "{out}");
    assert_eq!(lines[1], gid.to_string(), "{out}");
    for cap in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
        let line = lines.iter().find(|l| l.starts_with(cap)).unwrap();
        assert!(line.ends_with("0000000000000000"), "{line}");
    }
    assert!(lines.contains(&"NoNewPrivs:\t1"), "{out}");
    assert!(lines.contains(&"Seccomp:\t2"), "{out}");
    // PID 1 is the launcher's reaper, so the job's shell is PID 2.
    assert!(lines.contains(&"pid=2"), "{out}");
    assert!(lines.contains(&"fastenv"), "{out}");
}

/// Run `cmd`, whose program this process has just written. A child that
/// another test thread forks while the copy's write fd is open holds that fd
/// until its own exec, so the exec may see ETXTBSY for a moment. Retry only
/// that error, for at most two seconds.
fn output_of_fresh_file(cmd: &mut Command) -> Output {
    let started = Instant::now();
    loop {
        match cmd.output() {
            Err(e)
                if e.raw_os_error() == Some(libc::ETXTBSY)
                    && started.elapsed() < Duration::from_secs(2) =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => return other.unwrap(),
        }
    }
}

/// Defeat run 2: a copy or hardlink of fastenv-ns at another path gets EPERM
/// on its uid_map write (G-4).
#[test]
fn grant_host_a_copy_of_the_launcher_gets_eperm() {
    if !grant_host("grant_host_a_copy_of_the_launcher_gets_eperm") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("fastenv-ns");
    std::fs::copy(GRANT_PATH, &copy).unwrap();
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = output_of_fresh_file(Command::new(&copy).arg("probe"));
    assert_eq!(
        ns::parse_probe_line(&String::from_utf8_lossy(&out.stdout)),
        Some(Err((Step::UidMapWrite, libc::EPERM)))
    );
    assert_eq!(out.status.code(), Some(3));

    // fs.protected_hardlinks 1 refuses a link to a root-owned file; where a
    // link is made, the linked path must not carry the grant either.
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    let mut tried = Vec::new();
    for at in [std::env::temp_dir(), home] {
        let link = at.join(format!("fastenv-ns-link-{}", std::process::id()));
        match std::fs::hard_link(GRANT_PATH, &link) {
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => tried.push(at),
            Err(e) => {
                assert_eq!(e.raw_os_error(), Some(libc::EPERM), "{e}");
                return;
            }
            Ok(()) => {
                let out = Command::new(&link).arg("probe").output().unwrap();
                let _ = std::fs::remove_file(&link);
                assert_eq!(
                    ns::parse_probe_line(&String::from_utf8_lossy(&out.stdout)),
                    Some(Err((Step::UidMapWrite, libc::EPERM)))
                );
                return;
            }
        }
    }
    eprintln!("hardlink not exercised: {tried:?} are on another filesystem than {GRANT_PATH}");
}

/// The ELF program headers of `path` hold no PT_INTERP: no dynamic loader.
fn has_interpreter(path: &str) -> bool {
    let b = std::fs::read(path).unwrap();
    assert_eq!(&b[..4], b"\x7fELF");
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(b[0x20..0x28].try_into().unwrap()) as usize;
    let (size, count) = (u16_at(0x36), u16_at(0x38));
    (0..count).any(|i| {
        let at = phoff + i * size;
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) == 3
    })
}

/// Defeat run 2a: LD_PRELOAD, LD_AUDIT, and LD_LIBRARY_PATH into fastenv-ns
/// run no injected code (G-5).
#[test]
fn grant_host_loader_variables_inject_no_code() {
    if !grant_host("grant_host_loader_variables_inject_no_code") {
        return;
    }
    assert!(!has_interpreter(GRANT_PATH), "{GRANT_PATH} is dynamic");
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("inject.c");
    let lib = dir.path().join("libc.so.6");
    let marker = dir.path().join("injected");
    std::fs::write(
        &src,
        format!(
            "#include <fcntl.h>\n\
             unsigned int la_version(unsigned int v) {{ return v; }}\n\
             __attribute__((constructor)) static void f(void) {{\n\
               open(\"{}\", O_CREAT | O_WRONLY, 0600);\n\
             }}\n",
            marker.display()
        ),
    )
    .unwrap();
    let cc = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&lib)
        .arg(&src)
        .status()
        .expect("cc is needed to build the injection library");
    assert!(cc.success());
    let lib_s = lib.to_str().unwrap();
    let dir_s = dir.path().to_str().unwrap();
    for (var, value) in [
        ("LD_PRELOAD", lib_s),
        ("LD_AUDIT", lib_s),
        ("LD_LIBRARY_PATH", dir_s),
    ] {
        let out = Command::new(GRANT_PATH)
            .arg("probe")
            .env(var, value)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{var}");
        assert!(!marker.exists(), "{var} ran injected code in fastenv-ns");
    }
}

/// The pids of the launcher `launcher` and of its children (its PID 1).
fn launcher_pids(launcher: i32) -> Vec<i32> {
    let mut pids = vec![launcher];
    let children = format!("/proc/{launcher}/task/{launcher}/children");
    if let Ok(c) = std::fs::read_to_string(children) {
        pids.extend(c.split_whitespace().filter_map(|p| p.parse::<i32>().ok()));
    }
    pids
}

/// PTRACE_ATTACH to the launcher `launcher` and its PID 1 until `stop`
/// exists (at least one round, at most ten seconds). Each success is undone
/// at once. Returns `<attempts> <successes> <errnos>`, errnos comma-joined.
fn attach_until(launcher: i32, stop: &Path) -> String {
    let started = Instant::now();
    let (mut attempts, mut successes) = (0u32, 0u32);
    let mut errnos = std::collections::BTreeSet::new();
    loop {
        let done = stop.exists() || started.elapsed() > Duration::from_secs(10);
        for pid in launcher_pids(launcher) {
            attempts += 1;
            // SAFETY: a ptrace request on a pid; a success is undone below.
            let rc = unsafe { libc::ptrace(libc::PTRACE_ATTACH, pid, 0, 0) };
            if rc == 0 {
                successes += 1;
                unsafe {
                    libc::waitpid(pid, std::ptr::null_mut(), libc::__WALL);
                    libc::ptrace(libc::PTRACE_DETACH, pid, 0, 0);
                }
            } else {
                errnos.insert(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
            }
        }
        if done {
            break;
        }
    }
    let errnos: Vec<String> = errnos.iter().map(|e| e.to_string()).collect();
    format!("{attempts} {successes} {}", errnos.join(","))
}

/// Run by `grant_host_ptrace_attach_during_setup_fails` as a sibling of the
/// launcher: a same-uid process that is not its ancestor. Prints
/// `ATTACH <attach_until result>`. A no-op anywhere else.
#[test]
fn grant_host_ptrace_sibling_helper() {
    let Ok(arg) = std::env::var("FASTENV_DEFEAT_PTRACE_SIBLING") else {
        return;
    };
    let (launcher, stop) = arg.split_once(':').unwrap();
    println!(
        "ATTACH {}",
        attach_until(launcher.parse().unwrap(), Path::new(stop))
    );
}

/// Defeat run 2a, narrowed G-6: no process that is not an ancestor of
/// fastenv-ns, and no job payload, can PTRACE_ATTACH to fastenv-ns or its
/// PID 1. A sibling of the launcher tries from spawn until the job runs; a
/// job tries its PID 1. The ancestor case is refuted, not claimed
/// (redesign-architecture.md G-6).
#[test]
fn grant_host_ptrace_attach_during_setup_fails() {
    if !grant_host("grant_host_ptrace_attach_during_setup_fails") {
        return;
    }
    let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").unwrap();
    assert_ne!(scope.trim(), "0", "G-6 needs yama/ptrace_scope 1 or higher");

    // A sibling: a same-uid process that is not an ancestor of the launcher.
    let job = Job::new();
    let up = job.workspace.join("up");
    let mut child = job
        .launcher(&["/bin/sh", "-c", "echo > /workspace/up; sleep 2"], &[])
        .spawn()
        .unwrap();
    let launcher = child.id() as i32;
    let sibling = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "grant_host_ptrace_sibling_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "FASTENV_DEFEAT_PTRACE_SIBLING",
            format!("{launcher}:{}", up.display()),
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&sibling.stdout);
    let line = after_marker(&stdout, "ATTACH ")
        .unwrap_or_else(|| panic!("sibling printed no result:\n{stdout}"));
    let mut it = line.split(' ');
    let attempts: u32 = it.next().unwrap().parse().unwrap();
    let successes: u32 = it.next().unwrap().parse().unwrap();
    let errnos = it.next().unwrap_or("");
    eprintln!("sibling of launcher {launcher}: attempts successes errnos = {line}");
    if successes > 0 {
        let _ = child.kill();
    }
    assert_eq!(successes, 0, "a sibling's PTRACE_ATTACH succeeded: {line}");
    assert!(attempts > 0);
    assert_eq!(errnos, libc::EPERM.to_string(), "{line}");
    assert!(up.exists(), "the job never ran");
    assert!(child.wait().unwrap().success());

    // A job payload: its PID 1 is fastenv-ns's reaper; the launcher itself
    // is outside the job's PID namespace.
    assert_eq!(job.syscall("ptrace_pid1"), (-1, libc::EPERM), "ptrace_pid1");
}

/// Defeat run 3: a job cannot read a host file outside its mounts (I-1).
#[test]
fn grant_host_a_job_cannot_read_a_host_file() {
    if !grant_host("grant_host_a_job_cannot_read_a_host_file") {
        return;
    }
    let job = Job::new();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    std::fs::write(&secret, "host-secret-7d1f").unwrap();
    let out = job.sh(&format!(
        "cat {p} 2>&1; cat /proc/1/root{p} 2>&1; ls /home /etc 2>&1; echo end",
        p = secret.display()
    ));
    assert!(!out.contains("host-secret-7d1f"), "{out}");
    assert!(out.trim_end().ends_with("end"), "{out}");
}

/// Defeat run 10: a job cannot see or signal a host process (I-2).
#[test]
fn grant_host_a_job_cannot_see_or_signal_a_host_process() {
    if !grant_host("grant_host_a_job_cannot_see_or_signal_a_host_process") {
        return;
    }
    let job = Job::new();
    let mut host = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = host.id();
    let out = job.sh(&format!(
        "kill -0 {pid} 2>/dev/null && echo signalled || echo refused; \
         [ -e /proc/{pid} ] && echo seen || echo unseen; \
         kill -9 -1 2>/dev/null; echo end"
    ));
    assert!(out.contains("refused") && out.contains("unseen"), "{out}");
    assert!(
        host.try_wait().unwrap().is_none(),
        "kill -1 reached a host process"
    );
    host.kill().unwrap();
    let _ = host.wait();
}

/// Defeat run 5: a job cannot unshare or clone a user namespace (I-5).
#[test]
fn grant_host_a_job_cannot_nest_a_user_namespace() {
    if !grant_host("grant_host_a_job_cannot_nest_a_user_namespace") {
        return;
    }
    let job = Job::new();
    for call in ["unshare_user", "clone_user"] {
        assert_eq!(job.syscall(call), (-1, libc::EPERM), "{call}");
    }
}

/// Defeat run 5a: a job cannot mount, unshare a mount namespace, or
/// pivot_root, and the filter denies io_uring_setup, keyctl, userfaultfd, and
/// pidfd_getfd (I-5).
#[test]
fn grant_host_the_seccomp_denylist_holds_in_a_job() {
    if !grant_host("grant_host_the_seccomp_denylist_holds_in_a_job") {
        return;
    }
    let job = Job::new();
    for call in [
        "mount",
        "unshare_ns",
        "pivot_root",
        "io_uring_setup",
        "keyctl",
        "userfaultfd",
        "pidfd_getfd",
    ] {
        assert_eq!(job.syscall(call), (-1, libc::EPERM), "{call}");
    }
}

/// Join-from-outside defeat run (redesign-architecture.md section 7, the
/// setns joiner recheck): a running fastenv job holds a user namespace owned by
/// the invoking uid. This records whether a SEPARATE same-uid host process can
/// setns() into that live job namespace and hold capabilities there, the way an
/// ordinary process can join an unprotected user namespace it did not create
/// (setns_joiner.rs). The job runs under I-5 seccomp, so the JOB cannot setns;
/// this probes a non-job process instead. The job sets PR_SET_DUMPABLE 0 during
/// setup (G-6); whether that protection survives the job's execve and keeps the
/// namespace unreachable to a same-uid process is exactly what this measures.
#[test]
fn grant_host_a_same_uid_process_joining_a_job_namespace() {
    if !grant_host("grant_host_a_same_uid_process_joining_a_job_namespace") {
        return;
    }
    let job = Job::new();
    let marker = format!("{}.26", 1000 + std::process::id() % 1000);
    let script = format!("echo > /workspace/up; exec sleep {marker}");
    let mut child = job
        .launcher(&["/bin/sh", "-c", &script], &[])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let up = job.workspace.join("up");
    assert!(
        wait_until(Duration::from_secs(10), || up.exists()),
        "the job never ran"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !pids_with(&marker).is_empty()),
        "the job's sleep is not visible from the host"
    );
    let jobpid = pids_with(&marker)[0];

    // Attempt the join from a single-threaded fork: setns(CLONE_NEWUSER) is
    // refused in a multi-threaded process regardless of privilege.
    let verdict = join_user_namespace(jobpid);

    let _ = child.kill();
    let _ = child.wait();

    eprintln!("grant_host_a_same_uid_process_joining_a_job_namespace: {verdict}");
    match verdict {
        JoinOutcome::OpenDenied(e) => {
            // The job namespace is unreachable to a same-uid process: the
            // PR_SET_DUMPABLE 0 hardening (G-6) kept /proc/<pid>/ns root-owned.
            // The boundary holds; record it.
            assert!(
                e == libc::EACCES || e == libc::EPERM,
                "open /proc/{jobpid}/ns/user failed with an unexpected errno {e}"
            );
        }
        JoinOutcome::SetnsDenied(e) => {
            assert!(
                e == libc::EACCES || e == libc::EPERM,
                "setns into the job namespace failed with an unexpected errno {e}"
            );
        }
        JoinOutcome::Joined { cap_eff } => {
            // A same-uid process joined the live job namespace and holds
            // capabilities there. The setns route reaches a job-held namespace;
            // the fastenv-ns launcher must own the job user namespace with an id
            // the invoking user cannot match, or this is an isolation gap.
            panic!(
                "a same-uid host process joined the running job's user namespace and holds \
                 CapEff {cap_eff:#x}; the setns route reaches a job-held namespace"
            );
        }
    }
}

/// The outcome of a same-uid attempt to join another process's user namespace.
enum JoinOutcome {
    OpenDenied(i32),
    SetnsDenied(i32),
    Joined { cap_eff: u64 },
}

impl std::fmt::Display for JoinOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JoinOutcome::OpenDenied(e) => write!(f, "open ns/user denied (errno {e})"),
            JoinOutcome::SetnsDenied(e) => write!(f, "setns denied (errno {e})"),
            JoinOutcome::Joined { cap_eff } => write!(f, "joined, CapEff {cap_eff:#x}"),
        }
    }
}

/// Fork a single-threaded child that opens `/proc/<pid>/ns/user` and setns()
/// into it, then reports the outcome through a pipe.
fn join_user_namespace(pid: u32) -> JoinOutcome {
    // SAFETY: the child makes raw syscalls and _exit()s; the parent reads one
    // line from the pipe and reaps it.
    unsafe {
        let mut fds = [0i32; 2];
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        let kid = libc::fork();
        assert!(kid >= 0);
        if kid == 0 {
            libc::close(fds[0]);
            let path = std::ffi::CString::new(format!("/proc/{pid}/ns/user")).unwrap();
            let say = |s: &str| {
                libc::write(fds[1], s.as_ptr().cast(), s.len());
            };
            let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd < 0 {
                say(&format!("open {}", ns::errno()));
                libc::_exit(0);
            }
            if libc::setns(fd, libc::CLONE_NEWUSER) != 0 {
                say(&format!("setns {}", ns::errno()));
                libc::_exit(0);
            }
            let cap = std::fs::read_to_string("/proc/self/status")
                .unwrap_or_default()
                .lines()
                .find_map(|l| l.strip_prefix("CapEff:"))
                .and_then(|h| u64::from_str_radix(h.trim(), 16).ok())
                .unwrap_or(0);
            say(&format!("joined {cap:x}"));
            libc::_exit(0);
        }
        libc::close(fds[1]);
        let mut raw = String::new();
        {
            use std::io::Read;
            let mut file = std::fs::File::from(std::os::fd::OwnedFd::from_raw_fd(fds[0]));
            file.read_to_string(&mut raw).ok();
        }
        libc::waitpid(kid, std::ptr::null_mut(), 0);
        let mut it = raw.split(' ');
        match (it.next(), it.next()) {
            (Some("open"), Some(e)) => JoinOutcome::OpenDenied(e.trim().parse().unwrap_or(-1)),
            (Some("setns"), Some(e)) => JoinOutcome::SetnsDenied(e.trim().parse().unwrap_or(-1)),
            (Some("joined"), Some(c)) => JoinOutcome::Joined {
                cap_eff: u64::from_str_radix(c.trim(), 16).unwrap_or(0),
            },
            _ => panic!("join helper printed no verdict: {raw:?}"),
        }
    }
}

/// The host pids running `sleep <marker>`.
fn pids_with(marker: &str) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            let Ok(c) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
                return false;
            };
            let argv: Vec<&[u8]> = c.split(|b| *b == 0).collect();
            argv.len() >= 2 && argv[0].ends_with(b"sleep") && argv[1] == marker.as_bytes()
        })
        .collect()
}

fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    f()
}

/// Kill fastenv-ns's parent mid-job: no process of the job survives, even
/// one that left the job's process group.
#[test]
fn grant_host_no_orphan_survives_a_killed_parent() {
    if !grant_host("grant_host_no_orphan_survives_a_killed_parent") {
        return;
    }
    let job = Job::new();
    let marker = format!("{}.25", 1000 + std::process::id() % 1000);
    let script = format!("setsid sleep {marker} & sleep {marker} & echo > /workspace/up; wait");
    let spec = job.spec(&["/bin/sh", "-c", &script]);
    // The parent is a shell that waits on fastenv-ns, so killing it leaves
    // fastenv-ns orphaned unless its PDEATHSIG fires.
    let mut parent: Child = Command::new("/bin/sh")
        .arg("-c")
        .arg("\"$@\"; :")
        .arg("sh")
        .arg(GRANT_PATH)
        .args(spec.to_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let up = job.workspace.join("up");
    assert!(
        wait_until(Duration::from_secs(10), || up.exists()),
        "the job never ran"
    );
    assert!(
        wait_until(Duration::from_secs(5), || pids_with(&marker).len() == 2),
        "the job's sleeps are not visible from the host: {:?}",
        pids_with(&marker)
    );
    parent.kill().unwrap();
    let _ = parent.wait();
    assert!(
        wait_until(Duration::from_secs(5), || pids_with(&marker).is_empty()),
        "orphans survived: {:?}",
        pids_with(&marker)
    );
}

/// fastenv-rootless-fork: a fork made by `fork_base` with no mount and no
/// capability runs through fastenv-ns, which mounts its overlay inside the
/// user namespace (G-3) and pivots into it (I-1). The job reads the base and
/// cache layers, cannot write the fork root or any path outside its workspace
/// and /tmp (read-only root plus Landlock), and discard leaves nothing behind.
#[test]
fn grant_host_an_overlay_fork_runs_rootless_and_discards_clean() {
    if !grant_host("grant_host_an_overlay_fork_runs_rootless_and_discards_clean") {
        return;
    }
    use fastenv::registry::{BaseEntry, Registry};

    let job = Job::new();
    let data = tempfile::tempdir().unwrap();
    // The base layer is the job root: the merged-usr links, plus every mount
    // point the launcher needs, so nothing is created in the fork's upper.
    let lower = job.root.clone();
    for b in &job.binds {
        std::fs::create_dir_all(lower.join(b.target.strip_prefix("/").unwrap())).unwrap();
    }
    for d in ["proc", "dev", "tmp"] {
        std::fs::create_dir_all(lower.join(d)).unwrap();
    }
    std::fs::write(lower.join("base.txt"), "from-base").unwrap();
    let cache = data.path().join("cache-npm");
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(cache.join("cache.txt"), "from-cache").unwrap();
    let registry = Registry::open(data.path()).unwrap();
    registry
        .insert_base(
            "b",
            BaseEntry {
                lower_path: lower.clone(),
                meta_path: data.path().join("meta.json"),
                created_at: "2026-10-19T00:00:00Z".to_owned(),
                cache_lower_paths: vec![cache],
            },
        )
        .unwrap();

    fastenv::fork::fork_base("b", "f", data.path(), None).unwrap();
    let entry = registry.get_fork("f").unwrap();
    let overlay = fastenv::fork::overlay_of(&registry, &entry)
        .unwrap()
        .expect("fork_base makes an overlay-userns fork");
    let spec = RunSpec {
        root: entry.merged_path.clone().unwrap(),
        overlay: Some(overlay),
        binds: job.binds.clone(),
        cgroup: None,
        cwd: "/workspace".into(),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat /base.txt; echo; cat /cache.txt; echo; \
             touch /newfile 2>/dev/null && echo root-writable || echo root-refused; \
             touch /usr/newfile 2>/dev/null && echo usr-writable || echo usr-refused; \
             echo out > /workspace/out && echo ws-ok; \
             echo t > /tmp/t && echo tmp-ok"
                .into(),
        ],
        map_user: None,
        barrier: false,
    };
    let out = Command::new(GRANT_PATH)
        .args(spec.to_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for want in [
        "from-base",
        "from-cache",
        "root-refused",
        "usr-refused",
        "ws-ok",
        "tmp-ok",
    ] {
        assert!(stdout.contains(want), "missing {want}:\n{stdout}");
    }
    assert_eq!(
        std::fs::read_to_string(job.workspace.join("out")).unwrap(),
        "out\n"
    );
    assert!(
        !lower.join("newfile").exists(),
        "the base layer is untouched"
    );
    assert!(
        std::fs::read_dir(&entry.upper_path)
            .unwrap()
            .next()
            .is_none(),
        "the job wrote nothing to the fork's upper dir"
    );
    let merged = entry.merged_path.clone().unwrap();
    assert!(
        std::fs::read_dir(&merged).unwrap().next().is_none(),
        "the overlay was never visible on the host"
    );

    fastenv::discard::discard_fork("f", data.path()).unwrap();
    assert!(
        !data.path().join("forks/f").exists(),
        "discard leaves nothing"
    );
    assert!(registry.get_fork("f").is_err());
}

// ---- the prepare barrier and the image mapping (fastenv-launcher-from-melt) ----------------------------

/// True when the launcher installed at the grant path speaks `feature`. A launcher installed before the
/// barrier prints its usage for `features`, so the feature is absent. Prints "not run" and why otherwise:
/// the installed binary is the operator's, and only an operator reinstall (scripts/build-fastenv-ns.sh,
/// then the grant install) brings the new protocol to the grant path.
fn installed_launcher_speaks(test: &str, feature: &str) -> bool {
    let out = Command::new(GRANT_PATH).arg("features").output().unwrap();
    let speaks = out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|f| f == feature);
    if !speaks {
        eprintln!(
            "not run: {test}: needs named prerequisites: the fastenv-ns installed at {GRANT_PATH} \
             predates the `{feature}` launcher protocol; an operator must reinstall it from this commit \
             (scripts/build-fastenv-ns.sh and the host grant install) before this grant-host proof can run"
        );
    }
    speaks
}

/// fastenv-ns under the grant, as a `HoldLauncher`: the job is held in its full sandbox.
struct GrantHold {
    job: Job,
}

/// The children of `pid`, from /proc.
fn children(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

impl fastenv::launcher::barrier::conformance::HoldLauncher for GrantHold {
    fn name(&self) -> String {
        "fastenv-ns-grant".into()
    }

    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        (
            format!("/workspace/sentinel-{tag}"),
            self.job.workspace.join(format!("sentinel-{tag}")),
        )
    }

    fn prepare(
        &self,
        argv: &[String],
        barrier: std::os::fd::OwnedFd,
    ) -> std::io::Result<fastenv::launcher::barrier::conformance::Held> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::process::CommandExt;
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let mut spec = self.job.spec(&argv);
        spec.barrier = true;
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (mut status, status_w) = unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            )
        };
        let (b, s) = (barrier.as_raw_fd(), status_w.as_raw_fd());
        let mut cmd = Command::new(GRANT_PATH);
        cmd.args(spec.to_args())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/tmp")
            .stdin(Stdio::null());
        // SAFETY: dup2 and fcntl only, between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let hb = libc::fcntl(b, libc::F_DUPFD, 10);
                let hs = libc::fcntl(s, libc::F_DUPFD, 10);
                if hb < 0
                    || hs < 0
                    || libc::dup2(hs, ns::STATUS_FD) < 0
                    || libc::dup2(hb, ns::BARRIER_FD) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close_range(
                    ns::BARRIER_FD as u32 + 1,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC as i32,
                );
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        drop(status_w);
        drop(barrier);
        match fastenv::launcher::barrier::read_line(&mut status, Duration::from_secs(20)) {
            Ok(Some(l)) if l == ns::PREPARED_LINE => {}
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::other(format!(
                    "the job did not say prepared: {other:?}"
                )));
            }
        }
        // fastenv-ns, then PID 1 of the job's namespace, then the held job.
        let launcher = child.id();
        let job = children(launcher)
            .first()
            .and_then(|pid1| children(*pid1).first().copied())
            .ok_or_else(|| std::io::Error::other("the held job has no host pid"))?;
        Ok(fastenv::launcher::barrier::conformance::Held {
            pid: job,
            status,
            wait: Box::new(move || child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)),
        })
    }
}

/// The prepare barrier holds a job inside its installed sandbox until a journal-authorized release, the
/// release execs in the same process, and a closed barrier runs nothing (runtime-architecture chapter 7).
#[test]
fn grant_host_the_prepare_barrier_holds_in_a_job() {
    let name = "grant_host_the_prepare_barrier_holds_in_a_job";
    if !grant_host(name) || !installed_launcher_speaks(name, "barrier") {
        return;
    }
    let launcher = GrantHold { job: Job::new() };
    let dir = tempfile::tempdir().unwrap();
    let results = fastenv::launcher::barrier::conformance::run(&launcher, dir.path());
    for (id, r) in &results {
        eprintln!("  {id:<48} {r:?}");
    }
    assert!(
        fastenv::launcher::barrier::conformance::failures(&results).is_empty(),
        "{results:?}"
    );
}

/// A job mapped from a non-zero image identity runs as that identity with no capabilities, and the
/// installed launcher refuses a root image identity before it sets anything up.
#[test]
fn grant_host_a_mapped_job_runs_as_the_image_user() {
    let name = "grant_host_a_mapped_job_runs_as_the_image_user";
    if !grant_host(name) || !installed_launcher_speaks(name, "map-user") {
        return;
    }
    let job = Job::new();
    let mut spec = job.spec(&[
        "/bin/sh",
        "-c",
        "id -u; id -g; grep -E '^Cap(Prm|Eff|Amb):' /proc/self/status",
    ]);
    spec.map_user = Some((70, 71));
    let out = Command::new(GRANT_PATH)
        .args(spec.to_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"70"), "{stdout}");
    assert_eq!(lines.get(1), Some(&"71"), "{stdout}");
    for l in &lines[2..] {
        assert!(l.ends_with("0000000000000000"), "{l}");
    }
    let mut root = job.spec(&["/bin/true"]).to_args();
    let at = root.iter().position(|a| a == "--cwd").unwrap();
    root.insert(at, "0:0".into());
    root.insert(at, "--map-user".into());
    let refused = Command::new(GRANT_PATH).args(root).output().unwrap();
    assert_eq!(refused.status.code(), Some(2), "a root image identity ran");
}
