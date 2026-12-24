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
//
// Defeat runs 5 and 5a (I-5) are the grant-tier half of `fastenv-defeat-run-i5`.
// They share their call list, their syscall dispatch and their case ids with
// the fixture run in `fastenv::ns::i5_run`, which executes everywhere,
// including in CI, at fixture tier. The split is deliberate: a job's seccomp
// filter is installed once and seccomp is one-way, so the dropped-restriction
// defeat run can only happen in a fixture process, never in a job, and no
// launcher that installs a weakened filter exists. Until a protected grant
// runner executes the tests below, the grant-tier proof of I-5 is outstanding
// and the fixture run is advisory component evidence, not grant evidence.

use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use fastenv::conformance::acceptance::{AcceptanceRefusal, I5_DEFEAT_RUN};
use fastenv::conformance::{CaseKind, EvidenceTier, Outcome, ProviderKind};
use fastenv::grant::GRANT_PATH;
use fastenv::ns::i5_run::{self, CaseRecord, Confinement};
use fastenv::ns::{self, Bind, RunSpec, Step};

const REASON: &str = "needs named prerequisites: fastenv-ns at the grant path with its \
                      AppArmor userns profile; owned by the protected profile, set FASTENV_HOST_GRANT=1 on a grant host";

/// True when the grant-host runs should run. Prints "not run" otherwise.
fn grant_host(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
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
            relay: None,
            pinned_root: false,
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

    /// Run the syscall helper inside a job for `call` and return its output.
    /// The job's exit code is the helper's, or 128 + the signal that killed
    /// it, so a call the filter answers with SECCOMP_RET_KILL_PROCESS is read
    /// here and not through the helper's stdout, which never gets written.
    fn syscall_output(&self, call: &str) -> Output {
        let exe = std::env::current_exe().unwrap();
        self.run(
            &[
                exe.to_str().unwrap(),
                "--exact",
                "grant_host_syscall_helper",
                "--nocapture",
                "--test-threads=1",
            ],
            &[("FASTENV_DEFEAT_CALL", call)],
        )
    }

    /// Make `call` inside a job and return (return value, errno).
    fn syscall(&self, call: &str) -> (i64, i32) {
        let out = self.syscall_output(call);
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

/// PTRACE_ATTACH to `pid` and, on success, wait for it and detach. Returns
/// what the attach returned; errno is the attach's when it failed.
fn attach_and_detach(pid: i32) -> i64 {
    // SAFETY: ptrace on a pid; a successful attach is waited for and detached
    // before the call returns.
    unsafe {
        let rc = libc::ptrace(libc::PTRACE_ATTACH, pid, 0, 0) as i64;
        if rc == 0 {
            libc::waitpid(pid, std::ptr::null_mut(), libc::__WALL);
            libc::ptrace(libc::PTRACE_DETACH, pid, 0, 0);
        }
        rc
    }
}

/// Run inside a job by `Job::syscall`. A no-op anywhere else.
///
/// Every call but `ptrace_pid1`, `ptrace_pid:<pid>` and `open_ns_user:<pid>` is made by `ns::i5_run::make_call`, the same
/// dispatch the fixture payload uses, so the grant-host run and the fixture run
/// cannot drift to different calls or different arguments for one name.
#[test]
fn grant_host_syscall_helper() {
    let Ok(call) = std::env::var("FASTENV_DEFEAT_CALL") else {
        return;
    };
    let rc: i64 = match call.split_once(':') {
        // PID 1 of the job's PID namespace is fastenv-ns's reaper.
        None if call == "ptrace_pid1" => attach_and_detach(1),
        Some(("ptrace_pid", pid)) => attach_and_detach(pid.parse().unwrap()),
        Some(("open_ns_user", pid)) => {
            let path = std::ffi::CString::new(format!("/proc/{pid}/ns/user")).unwrap();
            // SAFETY: open of a NUL-terminated path; the process exits after.
            unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) as i64 }
        }
        _ => i5_run::make_call(&call),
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

/// Defeat run 5: a job cannot unshare or clone a user namespace (I-5). The
/// calls come from `ns::i5_run::USER_NAMESPACE_CALLS`, so this run and the
/// fixture run probe the same list.
#[test]
fn grant_host_a_job_cannot_nest_a_user_namespace() {
    if !grant_host("grant_host_a_job_cannot_nest_a_user_namespace") {
        return;
    }
    let job = Job::new();
    for call in i5_run::USER_NAMESPACE_CALLS {
        assert_eq!(job.syscall(call), (-1, libc::EPERM), "{call}");
    }
}

/// Defeat run 5a: after setup, a job cannot make any call on the filter's
/// denylist — the whole mount family, and the BPF, io_uring, keyring,
/// userfaultfd, pidfd and process_vm calls SEC-3 added. clone3 gets ENOSYS so
/// libc falls back to clone(2), whose flags the filter reads.
#[test]
fn grant_host_the_seccomp_denylist_holds_in_a_job() {
    if !grant_host("grant_host_the_seccomp_denylist_holds_in_a_job") {
        return;
    }
    let job = Job::new();
    for call in i5_run::MOUNT_FAMILY_CALLS
        .iter()
        .chain(i5_run::DENYLIST_CALLS)
    {
        assert_eq!(job.syscall(call), (-1, libc::EPERM), "{call}");
    }
    assert_eq!(job.syscall("clone3"), (-1, libc::ENOSYS), "clone3");
}

/// The positive host-grant control of defeat runs 5 and 5a: the same calls,
/// made by an ordinary process of the invoking uid on the grant host with no
/// fastenv filter installed. It answers the question a denial alone cannot —
/// would this host have allowed the call at all? — and every call it does
/// allow must then be denied inside a job.
///
/// The spike could not prove the mount family because the host denied it even
/// unconfined (section 7, run 5a). This control records that outcome by name
/// instead of reading the job's denial as proof.
#[test]
fn grant_host_the_control_outside_the_filter_shows_what_the_host_allows() {
    if !grant_host("grant_host_the_control_outside_the_filter_shows_what_the_host_allows") {
        return;
    }
    let job = Job::new();
    assert_eq!(job.sh("echo launcher-ran").trim(), "launcher-ran");
    let allowed = host_allows();
    eprintln!(
        "the grant host allows these unconfined: {}",
        if allowed.is_empty() {
            "none".to_owned()
        } else {
            allowed.join(", ")
        }
    );
    for call in &allowed {
        assert_eq!(
            job.syscall(call),
            (-1, libc::EPERM),
            "{call} is allowed unconfined on this host, so a job must be what denies it"
        );
    }
    assert!(
        !allowed.is_empty() || !i5_run::independent_layers().is_empty(),
        "this host allows none of the probed calls unconfined and no independent layer was \
         observed, so nothing here says what denies them"
    );
}

/// Each denylisted call an ordinary process of this uid may make on this host
/// with no fastenv filter installed. The probe forks for each call, so a
/// success has no effect on this process.
fn host_allows() -> Vec<&'static str> {
    let mut allowed = Vec::new();
    for call in i5_run::denied_calls() {
        let control = i5_run::probe(call, Confinement::Bare);
        eprintln!("control {call}: {control}");
        if control.succeeded() {
            allowed.push(call);
        }
    }
    allowed
}

/// Defeat run 5a, the architecture branch: an x32 syscall number inside a job
/// kills the whole process (SECCOMP_RET_KILL_PROCESS), so PID 1 of the job's
/// namespace exits 128 + SIGSYS. The control is the same number outside the
/// filter, which this kernel answers ENOSYS rather than killing, so the kill
/// is the filter's.
#[test]
fn grant_host_an_x32_syscall_kills_the_job() {
    if !grant_host("grant_host_an_x32_syscall_kills_the_job") {
        return;
    }
    if cfg!(not(target_arch = "x86_64")) {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "grant_host_an_x32_syscall_kills_the_job: the x32 ABI exists only on \
             x86_64 and this host is {}; the filter's foreign-architecture branch is covered by \
             ns::seccomp's static check alone",
                std::env::consts::ARCH
            ),
        );
        return;
    }
    let job = Job::new();
    let out = job.syscall_output("x32");
    assert_ne!(
        out.status.code(),
        Some(ns::SETUP_FAILED),
        "setup failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.status.code(),
        Some(128 + libc::SIGSYS),
        "an x32 syscall in a job exited {:?}, not 128 + SIGSYS:\n{}\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let control = i5_run::probe("x32", Confinement::Bare);
    assert!(
        !control.killed_by(libc::SIGSYS),
        "the control died by SIGSYS unconfined ({control}), so the kill is not the filter's"
    );
}

/// The positive case of I-5: the denylist is a denylist, so a job still does
/// ordinary work. The numbered battery of `ns::i5_run::ordinary_work` runs in
/// the job through the helper, and the shell, git, the compiler and the linker
/// the job root carries run as ordinary programs under the filter.
#[test]
fn grant_host_ordinary_syscalls_and_programs_work_in_a_job() {
    if !grant_host("grant_host_ordinary_syscalls_and_programs_work_in_a_job") {
        return;
    }
    let job = Job::new();
    let (step, errno) = job.syscall("ordinary");
    assert_eq!(
        (step, errno),
        (0, 0),
        "step {step} of the ordinary battery failed in a job with errno {errno}"
    );
    let out = job.sh(ORDINARY_PROGRAM_SCRIPT);
    assert!(
        !out.contains("failed="),
        "a program the job root carries failed under the filter:\n{out}"
    );
    assert!(out.trim_end().ends_with("end"), "{out}");
    eprintln!("grant_host_ordinary_syscalls_and_programs_work_in_a_job:\n{out}");
}

/// Runs each program the job root may carry and labels it `ran=`, `failed=` or
/// `absent=`. The shell itself ran the script, so a shell under the filter is
/// already shown by `sh-ran`.
const ORDINARY_PROGRAM_SCRIPT: &str = r#"echo sh-ran
for p in /usr/bin/git /usr/bin/cc /usr/bin/ld /usr/bin/rustc /usr/bin/cargo; do
  if [ -x "$p" ]; then
    if "$p" --version >/dev/null 2>&1; then echo "ran=$p"; else echo "failed=$p"; fi
  else
    echo "absent=$p"
  fi
done
echo end"#;

/// Defeat runs 5 and 5a as one record, checked against
/// `conformance::acceptance::I5_DEFEAT_RUN`.
///
/// It executes every case of that contract on the grant host and hands the
/// record to the contract, which returns only reasons to refuse. The
/// assertions here are about what the contract says, not about an accepted
/// state: the contract is at `PROPOSED_VERSION`, so it refuses every record,
/// and nothing in this test can make it pass. What it does prove is that the
/// cases executed, that none of them failed or went missing, and that a run
/// from a runner that is not protected is refused as advisory rather than read
/// as acceptance.
#[test]
fn grant_host_the_i5_defeat_run_is_recorded_and_checked_against_its_contract() {
    if !grant_host("grant_host_the_i5_defeat_run_is_recorded_and_checked_against_its_contract") {
        return;
    }
    let job = Job::new();
    assert_eq!(job.sh("echo launcher-ran").trim(), "launcher-ran");
    // Every payload case observed both real processes: fastenv-ns set the job
    // up and the payload made the call inside it.
    let both = || {
        vec![
            i5_run::LAUNCHER_PROCESS.to_owned(),
            i5_run::PAYLOAD_PROCESS.to_owned(),
        ]
    };

    let refusal_case = |id: &'static str, calls: &[&str]| {
        let mut assertions = 0;
        let mut failed = Vec::new();
        for call in calls {
            match job.syscall(call) {
                (-1, e) if e == libc::EPERM => assertions += 1,
                (rc, e) => failed.push(format!("{call}: rc {rc} errno {e} (expected EPERM)")),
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
            processes: both(),
        }
    };

    let allowed = host_allows();
    let layers = i5_run::independent_layers();
    let control = CaseRecord {
        id: i5_run::CASE_HOST_CONTROL,
        kind: CaseKind::Positive,
        outcome: if allowed.is_empty() {
            Outcome::Skipped {
                reason: format!(
                    "this grant host denies every probed call unconfined too, so the control \
                     cannot show it would allow one; the independent layers observed are: {}",
                    if layers.is_empty() {
                        "none".to_owned()
                    } else {
                        layers.join("; ")
                    }
                ),
            }
        } else {
            Outcome::Asserted {
                assertions: allowed.len() as u32,
            }
        },
        processes: vec![i5_run::LAUNCHER_PROCESS.to_owned()],
    };

    // The architecture case, through the job.
    let arch = if cfg!(target_arch = "x86_64") {
        let out = job.syscall_output("x32");
        if out.status.code() == Some(128 + libc::SIGSYS) {
            Outcome::RefusalVerified { assertions: 1 }
        } else {
            Outcome::Failed {
                reason: format!(
                    "an x32 syscall in a job exited {:?}, not 128 + SIGSYS",
                    out.status.code()
                ),
            }
        }
    } else {
        Outcome::Skipped {
            reason: format!(
                "the x32 ABI exists only on x86_64 and this host is {}",
                std::env::consts::ARCH
            ),
        }
    };

    // The ordinary case, through the job.
    let (step, errno) = job.syscall("ordinary");
    let programs = job.sh(ORDINARY_PROGRAM_SCRIPT);
    let ran = programs.lines().filter(|l| l.starts_with("ran=")).count();
    let ordinary = if step != 0 {
        Outcome::Failed {
            reason: format!("ordinary step {step} failed in a job with errno {errno}"),
        }
    } else if programs.contains("failed=") {
        Outcome::Failed {
            reason: format!("a program the job root carries failed under the filter:\n{programs}"),
        }
    } else {
        Outcome::Asserted {
            assertions: 1 + ran as u32,
        }
    };

    // The defeat run. A job's filter is installed once and seccomp is one-way,
    // so no job can run with a restriction dropped, and no launcher that could
    // install a weakened filter exists. The defeat run is therefore the
    // controlled fixture of `ns::i5_run`, run here beside the job, and it
    // observes the payload only — see "What the I-5 defeat run recorded" in
    // crates/fastenv/docs/redesign-architecture.md.
    let runs: Vec<_> = i5_run::denied_calls()
        .into_iter()
        .map(i5_run::run_call)
        .collect();
    for run in &runs {
        eprintln!("{run}");
    }
    let defeat = i5_run::defeat_case(&runs);

    let mut cases = vec![
        control,
        refusal_case(i5_run::CASE_NO_USER_NS, i5_run::USER_NAMESPACE_CALLS),
        refusal_case(i5_run::CASE_NO_MOUNT_FAMILY, i5_run::MOUNT_FAMILY_CALLS),
        refusal_case(i5_run::CASE_DENYLIST, i5_run::DENYLIST_CALLS),
        CaseRecord {
            id: i5_run::CASE_ARCH,
            kind: CaseKind::Refusal,
            outcome: arch,
            processes: both(),
        },
        CaseRecord {
            id: i5_run::CASE_ORDINARY,
            kind: CaseKind::Positive,
            outcome: ordinary,
            processes: both(),
        },
        defeat,
    ];
    for case in &cases {
        eprintln!("case {}: {:?}", case.id, case.outcome);
        assert!(
            !matches!(case.outcome, Outcome::Failed { .. }),
            "{}: {:?}",
            case.id,
            case.outcome
        );
    }
    cases.sort_by_key(|c| c.id);

    // A protected runner is what the contract needs; a developer host is
    // advisory. The run records what it is, it never claims the other.
    let protected = std::env::var("FORGE_PROTECTED_RUNNER").as_deref() == Ok("1");
    let run = i5_run::recorded_run(
        i5_run::RunLabel {
            head: &head_sha(),
            base: &base_sha(),
            profile: "ci-isolated",
            provider: "fastenv-ns",
            kind: ProviderKind::Native,
            evidence: EvidenceTier::Grant,
            protected,
        },
        cases,
    );
    eprintln!(
        "recorded run: head {} base {} profile {} protected {} kernel {} arch {} host_grant {}",
        run.head,
        run.base,
        run.profile,
        run.subject.protected,
        run.subject.host.kernel,
        run.subject.host.arch,
        run.subject.host.host_grant,
    );
    let refusals = I5_DEFEAT_RUN.refusals(&run);
    for refusal in &refusals {
        eprintln!("refused: {refusal:?}");
    }
    // The contract is a proposal, so it always refuses. Promoting it past
    // PROPOSED_VERSION is the owner's act, not this run's.
    assert!(refusals.contains(&AcceptanceRefusal::ContractIsProposal {
        feature: "fastenv-defeat-run-i5"
    }));
    // Nothing went missing and nothing failed.
    assert!(
        !refusals
            .iter()
            .any(|r| matches!(r, AcceptanceRefusal::MissingCase { .. })),
        "{refusals:?}"
    );
    assert!(
        !refusals
            .iter()
            .any(|r| matches!(r, AcceptanceRefusal::Failed { .. })),
        "{refusals:?}"
    );
    // The tier and the host are what a grant host gives.
    assert!(!refusals.contains(&AcceptanceRefusal::GrantHostAbsent));
    assert!(!refusals.iter().any(|r| matches!(
        r,
        AcceptanceRefusal::TierBelowContract { .. }
            | AcceptanceRefusal::TierAboveProviderCeiling { .. }
    )));
    // An unprotected runner is refused, never silently accepted.
    assert_eq!(
        refusals.contains(&AcceptanceRefusal::NotProtected),
        !protected,
        "a run's protected status must decide this refusal: {refusals:?}"
    );
}

/// The commit this run is at, or the empty string, which the contract refuses
/// as `MissingHead`. A run whose commit cannot be read is never recorded as
/// one that can.
fn head_sha() -> String {
    git(&["rev-parse", "HEAD"])
}

/// The trunk commit this branch is based on, by the same rule.
fn base_sha() -> String {
    git(&["rev-parse", "origin/main"])
}

fn git(args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// A running job whose launcher was started through `setsid -f`, so this test
/// process is not its ancestor. Dropping it kills the payload, which ends the
/// job; a payload nobody kills ends by itself when its sleep does.
struct DetachedJob {
    marker: String,
    payload: u32,
}

impl DetachedJob {
    fn start(job: &Job, marker: &str) -> DetachedJob {
        let script = format!("echo > /workspace/up; exec sleep {marker}");
        let log = job._dir.path().join("launcher.log");
        let status = Command::new("setsid")
            .arg("-f")
            .arg(GRANT_PATH)
            .args(job.spec(&["/bin/sh", "-c", &script]).to_args())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .status()
            .unwrap();
        assert!(status.success(), "setsid -f: {status}");
        assert!(
            wait_until(Duration::from_secs(10), || !pids_with(marker).is_empty()),
            "the job's sleep is not visible from the host: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        DetachedJob {
            marker: marker.to_owned(),
            payload: pids_with(marker)[0],
        }
    }
}

impl Drop for DetachedJob {
    fn drop(&mut self) {
        // Signal the pid only while it still runs this job's marker.
        if pids_with(&self.marker).contains(&self.payload) {
            // SAFETY: a signal to a process this test started.
            unsafe { libc::kill(self.payload as i32, libc::SIGKILL) };
        }
        wait_until(Duration::from_secs(5), || {
            pids_with(&self.marker).is_empty()
        });
    }
}

/// The parent of `pid`, from `/proc/<pid>/status`.
fn parent_of(pid: u32) -> u32 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .and_then(|p| p.trim().parse().ok())
        .unwrap()
}

/// CAP_SYS_ADMIN, bit 21 of a capability set.
const CAP_SYS_ADMIN_BIT: u64 = 1 << 21;

/// The pin of the boundary fastenv does not keep (redesign-architecture.md
/// section 7 item 11a; service-seam.md, "The same-uid join of a job user
/// namespace, pinned"). The invoking uid owns the job user namespace, so a
/// same-uid host process that is not an ancestor of the launcher can join the
/// payload's user namespace with CAP_SYS_ADMIN, PTRACE_ATTACH the payload and
/// open its memory. A kernel that refuses any of the three fails this test, so
/// the change is noticed and the documents are corrected. The job runs under
/// I-5 seccomp, so a job cannot do this; the prober is a host process.
#[test]
fn grant_host_a_same_uid_process_joining_a_job_namespace() {
    if !grant_host("grant_host_a_same_uid_process_joining_a_job_namespace") {
        return;
    }
    let job = Job::new();
    let running = DetachedJob::start(&job, &format!("60.{}1", std::process::id()));
    let target = running.payload;

    let mut ancestor = parent_of(parent_of(running.payload)); // the launcher
    while ancestor > 1 {
        ancestor = parent_of(ancestor);
        assert_ne!(
            ancestor,
            std::process::id(),
            "this process is an ancestor of the launcher, so Yama would not be tested"
        );
    }

    // The join runs in a single-threaded fork: setns(CLONE_NEWUSER) is refused
    // in a multi-threaded process regardless of privilege.
    let join = join_user_namespace(target);
    let attach = match attach_and_detach(target as i32) {
        0 => "returned 0".to_owned(),
        _ => format!("refused (errno {})", ns::errno()),
    };
    let mem = match std::fs::File::open(format!("/proc/{target}/mem")) {
        Ok(_) => "opened".to_owned(),
        Err(e) => format!("refused ({e})"),
    };
    let measured = format!("{join}; PTRACE_ATTACH {attach}; /proc/{target}/mem {mem}");
    eprintln!("grant_host_a_same_uid_process_joining_a_job_namespace: {measured}");

    let joined =
        matches!(join, JoinOutcome::Joined { cap_eff } if cap_eff & CAP_SYS_ADMIN_BIT != 0);
    assert!(
        joined && attach == "returned 0" && mem == "opened",
        "the same-uid boundary changed: {measured}. Measure it again, then update \
         crates/fastenv/docs/service-seam.md (\"The same-uid join of a job user namespace, \
         pinned\") and docs/engineering-strategy.md section 5"
    );
}

/// A job cannot reach another job of the same uid: with job B running, job A's
/// /proc lists no process of B, A cannot open the user namespace of B's payload
/// pid, and A cannot PTRACE_ATTACH that pid number.
#[test]
fn grant_host_a_job_cannot_reach_another_jobs_payload() {
    if !grant_host("grant_host_a_job_cannot_reach_another_jobs_payload") {
        return;
    }
    let b = Job::new();
    let marker = format!("60.{}2", std::process::id());
    let running = DetachedJob::start(&b, &marker);
    let payload = running.payload;
    let pid1 = parent_of(payload);
    let b_pids = [payload, pid1, parent_of(pid1)];
    // The control: the host reaches B's payload, so a failure inside A is the
    // job boundary and not a payload that is gone.
    let host = join_user_namespace(payload);
    assert!(matches!(host, JoinOutcome::Joined { .. }), "{host}");

    let a = Job::new();
    let seen = a.sh("for p in /proc/[0-9]*; do \
         printf '%s ' \"${p#/proc/}\"; tr '\\0' ' ' 2>/dev/null < \"$p/cmdline\"; echo; \
         done; echo end");
    assert!(seen.trim_end().ends_with("end"), "{seen}");
    assert!(seen.lines().any(|l| l.starts_with("1 ")), "{seen}");
    assert!(!seen.contains(&marker), "A lists B's command line:\n{seen}");
    for pid in b_pids {
        assert!(
            !seen.lines().any(|l| l.starts_with(&format!("{pid} "))),
            "A lists B's pid {pid}:\n{seen}"
        );
    }

    let (rc, open_errno) = a.syscall(&format!("open_ns_user:{payload}"));
    assert!(rc < 0, "A opened the user namespace of B's payload");
    assert!(
        [libc::ENOENT, libc::EACCES, libc::EPERM].contains(&open_errno),
        "open failed with an unexpected errno {open_errno}"
    );

    let call = format!("ptrace_pid:{payload}");
    let out = a.syscall_output(&call);
    let ptrace = if out.status.code() == Some(128 + libc::SIGSYS) {
        "killed by SIGSYS".to_owned()
    } else {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = after_marker(&stdout, &format!("CALL {call} "))
            .unwrap_or_else(|| panic!("helper printed no result for {call}:\n{stdout}"));
        let refused = [libc::EPERM, libc::ESRCH].map(|e| format!("-1 {e}"));
        assert!(
            refused.iter().any(|r| r == line),
            "A's PTRACE_ATTACH of B's payload pid answered {line}"
        );
        line.to_owned()
    };
    eprintln!(
        "grant_host_a_job_cannot_reach_another_jobs_payload: B payload {payload}; \
         A open ns/user errno {open_errno}; A ptrace {ptrace}"
    );
    assert!(
        pids_with(&marker).contains(&payload),
        "B ended while A was probing it"
    );
}

/// The part of the join boundary that holds (feature
/// `fastenv-same-uid-process-can-join-job-user-namespace`). The launcher and its
/// PID 1 keep the memory map they had before the unshare, so their mm belongs to
/// the host user namespace and PR_SET_DUMPABLE 0 makes /proc/<pid>/ns/user
/// unreachable to a same-uid process: the open is refused. The job payload does
/// not have that protection (its execve builds a new mm in the job namespace,
/// which the invoking uid owns), and
/// `grant_host_a_same_uid_process_joining_a_job_namespace` pins that boundary.
#[test]
fn grant_host_the_launcher_and_its_pid1_are_unreachable_to_a_same_uid_process() {
    if !grant_host("grant_host_the_launcher_and_its_pid1_are_unreachable_to_a_same_uid_process") {
        return;
    }
    let job = Job::new();
    let mut child = job
        .launcher(
            &["/bin/sh", "-c", "echo > /workspace/up; exec sleep 31"],
            &[],
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let up = job.workspace.join("up");
    assert!(
        wait_until(Duration::from_secs(10), || up.exists()),
        "the job never ran"
    );
    let verdicts: Vec<(i32, String)> = launcher_pids(child.id() as i32)
        .into_iter()
        .map(|p| (p, join_user_namespace(p as u32).to_string()))
        .collect();
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        verdicts.len() >= 2,
        "no PID 1 under the launcher: {verdicts:?}"
    );
    for (pid, v) in &verdicts {
        assert!(
            v.contains("denied (errno 13)") || v.contains("denied (errno 1)"),
            "pid {pid}: {v}"
        );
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
// fork, registry and discard are `redesign-pending` modules.
#[cfg(feature = "redesign-pending")]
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
        relay: None,
        pinned_root: false,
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
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: needs named prerequisites: the fastenv-ns installed at {GRANT_PATH} \
             predates the `{feature}` launcher protocol; an operator must reinstall it from this commit \
             (scripts/build-fastenv-ns.sh and the host grant install) before this grant-host proof can run"));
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
            // This test's own launcher hands over no capture pipe. The
            // production `NsHold` does (`tests/ns_job_output_capture.rs`).
            output: None,
            // On the fastenv-ns path the relay agent is a child of the job's
            // own PID 1, so the kernel reaps it with the namespace.
            relay_agent: None,
        })
    }
}

/// `JobMounts::apply` (fastenv-launcher-job-root-and-volume-mounts) on the installed fastenv-ns: the
/// daemon's root and binds replace the spec's, a writable volume bind accepts a write that lands in the
/// operator's directory, and a read-only bind refuses one. The root here is the harness's stand-in job
/// root, not a pinned layer-cache tree: pivoting into a real pinned tree is not observed by this test.
#[test]
fn grant_host_job_mounts_bind_a_volume_writable_and_another_read_only() {
    let name = "grant_host_job_mounts_bind_a_volume_writable_and_another_read_only";
    if !grant_host(name) {
        return;
    }
    let job = Job::new();
    let vol = tempfile::tempdir().unwrap();
    let rw = vol.path().join("rw");
    let ro = vol.path().join("ro");
    std::fs::create_dir(&rw).unwrap();
    std::fs::create_dir(&ro).unwrap();
    let mut binds: Vec<Bind> = job
        .binds
        .iter()
        .filter(|b| b.target != Path::new("/workspace"))
        .cloned()
        .collect();
    binds.push(Bind {
        source: rw.clone(),
        target: "/vol-rw".into(),
        read_only: false,
    });
    binds.push(Bind {
        source: ro.clone(),
        target: "/vol-ro".into(),
        read_only: true,
    });
    let mounts = fastenv::launcher::barrier::JobMounts {
        root: Some(job.root.clone()),
        binds,
    };
    assert_eq!(mounts.check_shape(), Ok(()));
    let mut spec = job.spec(&[
        "/bin/sh",
        "-c",
        "echo w > /vol-rw/f; echo r > /vol-ro/f 2>/dev/null; echo ro-write=$?",
    ]);
    mounts.apply(&mut spec);
    spec.cwd = "/".into();
    let mut cmd = Command::new(GRANT_PATH);
    cmd.args(spec.to_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null());
    let out = cmd.output().unwrap();
    assert_ne!(out.status.code(), Some(ns::SETUP_FAILED), "{out:?}");
    assert_eq!(std::fs::read(rw.join("f")).unwrap(), b"w\n");
    assert!(!ro.join("f").exists(), "the read-only bind took a write");
    assert!(
        // dash reports a failed redirection as status 2, bash as 1: any non-zero status is a refusal.
        String::from_utf8_lossy(&out.stdout).contains("ro-write=")
            && !String::from_utf8_lossy(&out.stdout).contains("ro-write=0"),
        "{out:?}"
    );
}

/// A stand-in for a pinned image tree: the mount points a job needs, the host's merged-usr links and
/// nothing writable-by-policy. Its directories are mode 0755 and owned by the test's user on purpose, so
/// that a refused write is the launcher's read-only root and not file permissions.
fn stand_in_pinned_tree(with_volume_points: bool) -> tempfile::TempDir {
    let tree = tempfile::tempdir().unwrap();
    let mut dirs = vec!["usr", "proc", "dev", "tmp"];
    if with_volume_points {
        dirs.extend(["vol-rw", "vol-ro"]);
    }
    for d in dirs {
        std::fs::create_dir(tree.path().join(d)).unwrap();
    }
    for top in ["bin", "sbin", "lib", "lib32", "lib64"] {
        if let Ok(to) = std::fs::read_link(Path::new("/").join(top)) {
            std::os::unix::fs::symlink(to, tree.path().join(top)).unwrap();
        }
    }
    tree
}

fn tree_listing(tree: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(tree)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The production launcher (`launcher::ns_hold::NsHold`) pivots into a pinned tree and mounts a writable
/// volume and a read-only volume, on the installed fastenv-ns. A write into the tree and a write through the
/// read-only bind are both refused, and the tree on the host is unchanged. Needs the launcher feature
/// `pinned-root`: a launcher installed before this commit reports "not run" by name.
///
/// Defeat run: the same mount point missing from the tree is refused with the pinned flag and created in
/// the tree without it, which is the write the flag exists to stop.
///
/// The tree is a harness stand-in (a directory laid out by this test), not a layer-cache tree that
/// `LiveImageAdmission` expanded and pinned: the pin and the manifest recheck are
/// `tests/native_seam_services.rs`. The pivot into a real expanded image is not observed here.
#[test]
fn grant_host_the_production_launcher_pivots_into_a_pinned_tree_and_mounts_volumes() {
    use fastenv::launcher::barrier::{HoldLauncher, JobMounts};
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let name = "grant_host_the_production_launcher_pivots_into_a_pinned_tree_and_mounts_volumes";
    if !grant_host(name) || !installed_launcher_speaks(name, "pinned-root") {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let launcher = fastenv::launcher::ns_hold::NsHold::observe(
        GRANT_PATH,
        work.path().join("ws"),
        work.path().join("scratch"),
    );
    std::fs::create_dir_all(work.path().join("ws")).unwrap();
    std::fs::create_dir_all(work.path().join("scratch")).unwrap();
    assert!(
        launcher.mounts_job_root_and_volumes(),
        "the installed launcher lists pinned-root yet the production launcher claims no mount: {:?}",
        launcher.features()
    );

    let tree = stand_in_pinned_tree(true);
    let before = tree_listing(tree.path());
    let rw = work.path().join("rw");
    let ro = work.path().join("ro");
    std::fs::create_dir(&rw).unwrap();
    std::fs::create_dir(&ro).unwrap();
    let mounts = JobMounts {
        root: Some(tree.path().to_path_buf()),
        binds: vec![
            Bind {
                source: "/usr".into(),
                target: "/usr".into(),
                read_only: true,
            },
            Bind {
                source: rw.clone(),
                target: "/vol-rw".into(),
                read_only: false,
            },
            Bind {
                source: ro.clone(),
                target: "/vol-ro".into(),
                read_only: true,
            },
        ],
    };
    assert_eq!(mounts.check_shape(), Ok(()));
    let script = "echo w > /vol-rw/f; \
                  (echo r > /vol-ro/f) 2>/dev/null && echo ro=0 > /vol-rw/ro || echo ro=1 > /vol-rw/ro; \
                  (echo t > /tree-file) 2>/dev/null; echo tree-write=$? > /vol-rw/tree; \
                  (mkdir /tree-dir) 2>/dev/null; echo tree-mkdir=$? >> /vol-rw/tree; \
                  ls / > /vol-rw/root";
    let argv: Vec<String> = ["/bin/sh", "-c", script].map(String::from).to_vec();

    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let (read, mut write) = unsafe {
        (
            OwnedFd::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    };
    let _ = read.as_raw_fd();
    let held = launcher
        .prepare_mounted(
            &argv,
            read,
            Vec::new(),
            &fastenv::relay::AgentSpec::default(),
            &mounts,
        )
        .expect("the production launcher holds a job in a pinned tree");
    // Held: no workload code has run yet.
    assert!(
        !rw.join("f").exists(),
        "the workload ran before the barrier was released"
    );
    write.write_all(&[ns::BARRIER_RELEASE]).unwrap();
    drop(write);
    let code = (held.wait)();
    assert_ne!(code, ns::SETUP_FAILED, "the job did not start");

    assert_eq!(
        std::fs::read(rw.join("f")).unwrap(),
        b"w\n",
        "the writable volume took no write"
    );
    assert!(!ro.join("f").exists(), "the read-only bind took a write");
    let tree_report = std::fs::read_to_string(rw.join("tree")).unwrap();
    assert!(
        tree_report.contains("tree-write=")
            && tree_report.contains("tree-mkdir=")
            && !tree_report.contains("=0"),
        "the pinned root accepted a write: {tree_report}"
    );
    // The script records a boolean, so the check does not depend on which
    // status /bin/sh gives a failed redirection (dash 2, bash 1).
    let ro_report = std::fs::read_to_string(rw.join("ro")).unwrap();
    assert!(
        ro_report.contains("ro=1"),
        "the read-only bind accepted a write: {ro_report}"
    );
    let root_listing = std::fs::read_to_string(rw.join("root")).unwrap();
    assert!(
        root_listing.contains("vol-rw") && root_listing.contains("usr"),
        "{root_listing}"
    );
    assert!(
        !root_listing
            .split_whitespace()
            .any(|e| e == "home" || e == "etc"),
        "the job sees the host root, not the pinned tree: {root_listing}"
    );
    assert_eq!(
        tree_listing(tree.path()),
        before,
        "the pinned tree on the host changed"
    );

    // Defeat run: a tree that lacks a mount point.
    let run_direct = |pinned: bool, tree: &Path| {
        let mut spec = RunSpec {
            root: tree.to_path_buf(),
            overlay: None,
            binds: vec![Bind {
                source: rw.clone(),
                target: "/vol-rw".into(),
                read_only: false,
            }],
            cgroup: None,
            cwd: "/".into(),
            command: vec!["/nonexistent".into()],
            map_user: None,
            barrier: false,
            relay: None,
            pinned_root: pinned,
        };
        spec.pinned_root = pinned;
        Command::new(GRANT_PATH)
            .args(spec.to_args())
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let bare = stand_in_pinned_tree(false);
    let refused = run_direct(true, bare.path());
    assert_eq!(refused.status.code(), Some(ns::SETUP_FAILED), "{refused:?}");
    assert!(
        !bare.path().join("vol-rw").exists(),
        "a pinned tree was given a mount point"
    );
    let defeated_tree = stand_in_pinned_tree(false);
    let _ = run_direct(false, defeated_tree.path());
    assert!(
        defeated_tree.path().join("vol-rw").exists(),
        "defeat run: without the pinned flag the launcher writes into the tree (the mutation is accepted)"
    );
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

// ---- the version 1 lifecycle server (fastenv-wire-lifecycle-server) ------------------------------------

/// The grant-tier half of `crates/fastenv/tests/wire_lifecycle.rs`: the same version 1 server, the same
/// client and the same assertions, with nothing fixtured. The launcher is the `fastenv-ns` installed at the
/// grant path, so the job runs in its full sandbox; the cgroup is a real cgroup v2 cgroup under this uid's
/// delegated subtree, so the journalled process identity and `recovery::reconcile` prove membership from the
/// kernel instead of from a file.
///
/// Prerequisites, each named: FASTENV_HOST_GRANT=1 on a grant host, a `fastenv-ns` at the grant path that
/// speaks the `barrier` protocol, and a delegated `user@UID.service` cgroup v2 subtree with the cpu, memory
/// and pids controllers. Without them this prints "not run" and why, and the grant-tier proof of the version
/// 1 server stays outstanding. It is listed in ci/not-run-in-ci.tsv.
#[test]
fn grant_host_the_v1_lifecycle_server_runs_a_real_service() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use fastenv::backend::{
        Backend, Credentials, DeploymentId, Envelope, Generation, ImageRef, IncarnationId,
        Lifecycle, Limits, Mutation, NetworkSpec, OperationState, RequestId, Scope, ServiceId,
        ServiceSpec, SessionId, UnixTransport, WireBackend,
    };
    use fastenv::launcher::barrier::host_boot_id;
    use fastenv::run_cgroup::delegation_root;
    use fastenv::socket_grant::{Enrollment, Grant, Peer};
    use fastenv::wire_server;

    let name = "grant_host_the_v1_lifecycle_server_runs_a_real_service";
    if !grant_host(name) || !installed_launcher_speaks(name, "barrier") {
        return;
    }
    let my_cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let Some(delegated) = delegation_root(&my_cgroup, Path::new("/sys/fs/cgroup")) else {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{name}: needs named prerequisites: a cgroup v2 subtree delegated to this uid \
             (user@UID.service) with the cpu, memory and pids controllers"
            ),
        );
        return;
    };
    let lim = fastenv::run_cgroup::Limits {
        memory: Some(1 << 28),
        pids: Some(64),
        cpus: Some(1.0),
        cpu_weight: None,
    };
    if let Err(e) = fastenv::run_cgroup::check_controllers(&delegated, &lim) {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{name}: needs named prerequisites: {e}"),
        );
        return;
    }
    // The reserved root this daemon owns, under the delegated subtree, and the
    // same path as a member of it reports in /proc/<pid>/cgroup.
    let reported_delegated = delegated
        .strip_prefix("/sys/fs/cgroup")
        .map(|p| format!("/{}", p.display()))
        .unwrap_or_else(|_| "/".to_owned());
    let reserved_name = format!("fastenv-v1-{}", std::process::id());
    let reserved = delegated.join(&reserved_name);
    let _ = std::fs::create_dir(&reserved);
    assert!(reserved.is_dir(), "cannot make {}", reserved.display());
    let reported_reserved = format!(
        "{}/{reserved_name}",
        reported_delegated.trim_end_matches('/')
    );
    for c in ["cpu", "memory", "pids"] {
        let _ = std::fs::write(reserved.join("cgroup.subtree_control"), format!("+{c}"));
    }

    let dir = tempfile::tempdir().unwrap();
    let job = Job::new();
    let boot = host_boot_id().unwrap();
    let cfg = wire_server::Config::new(
        dir.path().join("state"),
        &boot,
        reserved.clone(),
        &reported_reserved,
    );
    // The real launcher at the grant path. The job root, its binds and its
    // overlay are the launcher's; this feature wires no image admission.
    let launcher = Arc::new(GrantHold { job });
    let server = wire_server::Server::open(
        cfg,
        launcher,
        Box::new(fastenv::recovery::LinuxProbe::new(
            Path::new("/sys/fs/cgroup"),
            &reported_reserved,
        )),
    )
    .expect("open the version 1 server on the grant host");

    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    assert_ne!(uid, 0, "the version 1 server never runs as host root");
    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(Enrollment::controller("caller", &peer, &boot))
        .expect("enroll the caller");
    let digest = format!("sha256:{}", "d".repeat(64));
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    let grant = Grant {
        ops: set(&[
            "capabilities",
            "create",
            "prepare",
            "activate",
            "status",
            "operation",
            "stop",
            "remove",
        ]),
        deployments: set(&["shop"]),
        services: set(&["render"]),
        replica_families: Default::default(),
        images: set(&[&digest]),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: set(&["grant"]),
        profiles: set(&["native-worker"]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 8_000),
            ("pids", 4_096),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        mutation_budget: None,
    };
    let issued = server
        .authority()
        .issue_root("caller", "job-grant-v1", grant, None, None)
        .expect("issue the caller's token");
    let sock = dir.path().join("s");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });

    let t = UnixTransport::connect(&sock).expect("connect");
    let c = WireBackend::connect_with_token(t, &[1], issued.token.expose()).expect("negotiate");
    let caps = c.capabilities().unwrap();
    assert_eq!(
        caps.operations,
        vec!["create", "prepare", "activate", "replace", "stop", "exec", "remove"]
    );
    assert_eq!(caps.credential_modes, vec!["none"]);

    let scope = Scope {
        deployment_id: DeploymentId::parse("shop").unwrap(),
        service_id: ServiceId::parse("render").unwrap(),
    };
    let uuid = |n: u64| format!("00000000-0000-4000-8000-{n:012x}");
    let session = SessionId::parse(&uuid(1)).unwrap();
    let env =
        |request: u64, gen: Option<u64>, inc: Option<&IncarnationId>, body: Mutation| Envelope {
            protocol: 1,
            session: session.clone(),
            request: RequestId::parse(&uuid(request)).unwrap(),
            scope: scope.clone(),
            expected_generation: gen.and_then(Generation::new),
            incarnation: inc.cloned(),
            body,
        };
    let spec = ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest.clone(),
        },
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "echo ran > /workspace/ran; exec sleep 300".into(),
        ],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(1 << 28),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: Some(0),
        },
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    };
    let result = |op: &fastenv::backend::Operation| match &op.state {
        OperationState::Succeeded { result } => result.clone(),
        other => panic!("expected success, got {other:?}"),
    };

    let created = c
        .submit(&env(10, None, None, Mutation::Create { spec }))
        .expect("create");
    assert_eq!(result(&created)["generation"], serde_json::json!(1));
    let prepared = c
        .submit(&env(11, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(result(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    // The cgroup is a real one, under the reserved root, named for the incarnation.
    let cg = reserved.join(format!("inc-{inc}"));
    assert!(cg.is_dir(), "{} is not a cgroup", cg.display());
    assert_eq!(
        std::fs::read_to_string(cg.join("pids.max")).unwrap().trim(),
        "64",
        "the admitted pids limit is not on the cgroup"
    );
    let members = std::fs::read_to_string(cg.join("cgroup.procs")).unwrap();
    assert!(
        !members.trim().is_empty(),
        "the held job is not in its cgroup"
    );
    // The barrier holds: no image code has run.
    std::thread::sleep(Duration::from_millis(500));
    let snap = c.snapshot(&scope).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Prepared);

    let activated = c
        .submit(&env(12, Some(1), Some(&inc), Mutation::Activate))
        .expect("activate");
    let job_pid = result(&activated)["pid"].as_u64().unwrap() as u32;
    let snap = c.snapshot(&scope).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Running);
    // The journalled identity is the kernel's: the cgroup it names holds the pid.
    let members = std::fs::read_to_string(cg.join("cgroup.procs")).unwrap();
    assert!(
        members.split_whitespace().any(|p| p == job_pid.to_string()),
        "the running job {job_pid} is not in {}: {members}",
        cg.display()
    );

    let stopped = c
        .submit(&env(
            13,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 5 },
        ))
        .expect("stop");
    assert!(matches!(stopped.state, OperationState::Succeeded { .. }));
    let removed = c
        .submit(&env(14, Some(1), Some(&inc), Mutation::Remove))
        .expect("remove");
    assert!(matches!(removed.state, OperationState::Succeeded { .. }));
    assert!(
        !cg.exists(),
        "the incarnation's cgroup outlived it: {}",
        cg.display()
    );
    let snap = c.snapshot(&scope).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Removed);
    let _ = std::fs::remove_dir(&reserved);
}
