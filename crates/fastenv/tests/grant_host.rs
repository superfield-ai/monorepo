// grant_host.rs — the defeat runs of redesign-architecture.md section 7 that
// need the fastenv host grant.
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md sections 3 and 7
//   - ci/not-run-in-ci.tsv (each test here, with the reason)
//
// Each test runs only when FASTENV_HOST_GRANT=1, on a host where the operator
// installed a static fastenv-ns (scripts/build-fastenv-ns.sh) at
// grant::GRANT_PATH with its AppArmor profile. Otherwise it prints that it was
// not run and why, and returns. With FASTENV_HOST_GRANT=1 and no working
// grant, every test fails: `fastenv probe` must pass first.
//
// The jobs run directly through the launcher at the grant path, in a root
// built from the host's /usr bound read-only. Syscall probes inside a job run
// this test binary again as `grant_host_syscall_helper`, which makes the call
// FASTENV_DEFEAT_CALL names and prints the result.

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
        let line = stdout
            .lines()
            .find_map(|l| l.strip_prefix(&format!("CALL {call} ")))
            .unwrap_or_else(|| {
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
    let out = Command::new(&copy).arg("probe").output().unwrap();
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

/// Defeat run 2a: PTRACE_ATTACH to fastenv-ns and to its PID 1 fails from
/// spawn until the job runs (G-6).
#[test]
fn grant_host_ptrace_attach_during_setup_fails() {
    if !grant_host("grant_host_ptrace_attach_during_setup_fails") {
        return;
    }
    let job = Job::new();
    let up = job.workspace.join("up");
    let mut child = job
        .launcher(&["/bin/sh", "-c", "echo > /workspace/up; sleep 2"], &[])
        .spawn()
        .unwrap();
    let launcher = child.id() as i32;
    let started = Instant::now();
    let mut attempts = 0;
    while !up.exists() && started.elapsed() < Duration::from_secs(10) {
        let mut pids = vec![launcher];
        let children = format!("/proc/{launcher}/task/{launcher}/children");
        if let Ok(c) = std::fs::read_to_string(children) {
            pids.extend(c.split_whitespace().filter_map(|p| p.parse::<i32>().ok()));
        }
        for pid in pids {
            attempts += 1;
            // SAFETY: a ptrace request on a pid; a success is undone below.
            let rc = unsafe { libc::ptrace(libc::PTRACE_ATTACH, pid, 0, 0) };
            if rc == 0 {
                unsafe {
                    libc::waitpid(pid, std::ptr::null_mut(), libc::__WALL);
                    libc::ptrace(libc::PTRACE_DETACH, pid, 0, 0);
                }
                let _ = child.kill();
                panic!("PTRACE_ATTACH to {pid} succeeded during setup");
            }
        }
    }
    assert!(up.exists(), "the job never ran");
    assert!(attempts > 0);
    assert!(child.wait().unwrap().success());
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
