//! `ctl-unprivileged-by-default`: the whole user-mode loop runs with `HOME`
//! and the XDG variables pointing at a scratch directory and opens or
//! creates nothing under the root `etc`, `var`, `run` or `tmp` folders,
//! except read-only system files.
//!
//! Under `strace -f`, as the invoking (unprivileged) user, the test installs
//! flowd with `scripts/install-flowd.sh`, starts the installed `flowd`, runs
//! a feature through `forgectl` (`add-feature`, `sync-all`, which runs its CI
//! step in a container through flowd, then `merge-feature`), and asks
//! `workctl status`. Every traced file syscall is then checked: a write,
//! create, remove or rename of anything under a root folder fails the test,
//! as does a read under `var`, `tmp` or `run` other than the NSS user
//! database glibc consults there. Reads of `etc` (the linker cache, NSS and
//! git's system config) are the read-only system files the criteria allow.
//! The docker socket is a `connect`, not an open, so it is outside the trace
//! — the documented carve-out (`docs/technical/daemon.md` §5.0).
//!
//! The scratch directory is under `CARGO_TARGET_TMPDIR`, never the temp
//! folder, and `TMPDIR` and `XDG_RUNTIME_DIR` are unset, so anything that
//! still falls back to the root `tmp` folder or `run` is caught. It found
//! one: flowd wrote each step's `--env-file` to the root `tmp` folder.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const ROOTS: [&str; 4] = ["/etc", "/var", "/run", "/tmp"];

/// The NSS user databases glibc's `systemd`/`userdb` modules read under the
/// root `run` folder, read-only, for every user or group lookup.
const NSS_READS: [&str; 3] = ["/run/systemd/userdb", "/run/userdb", "/run/host/userdb"];

/// Syscalls that change the filesystem whatever their flags.
const MUTATING: [&str; 22] = [
    "creat",
    "mkdir",
    "mkdirat",
    "unlink",
    "unlinkat",
    "rmdir",
    "rename",
    "renameat",
    "renameat2",
    "link",
    "linkat",
    "symlink",
    "symlinkat",
    "chmod",
    "fchmodat",
    "chown",
    "lchown",
    "fchownat",
    "truncate",
    "mknod",
    "mknodat",
    "utimensat",
];

const OPENS: [&str; 3] = ["open", "openat", "openat2"];

fn under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The syscall name and first quoted path of one `strace -f` line, if it
/// has both: `1234 openat(AT_FDCWD, "/etc/x", O_RDONLY) = 3`.
fn call_and_path(line: &str) -> Option<(&str, &str)> {
    let open_paren = line.find('(')?;
    let call = line[..open_paren].rsplit(' ').next()?.trim();
    let rest = &line[open_paren + 1..];
    let start = rest.find('"')? + 1;
    let end = start + rest[start..].find('"')?;
    Some((call, &rest[start..end]))
}

/// Every line of `trace` that opens or creates a file under a root folder,
/// other than a read-only open of a system file.
fn root_path_violations(trace: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in trace.lines() {
        let Some((call, path)) = call_and_path(line) else {
            continue;
        };
        if !ROOTS.iter().any(|root| under(path, root)) {
            continue;
        }
        let writes = MUTATING.contains(&call)
            || (OPENS.contains(&call)
                && ["O_WRONLY", "O_RDWR", "O_CREAT", "O_TRUNC", "O_APPEND"]
                    .iter()
                    .any(|flag| line.contains(flag)));
        let system_read = under(path, "/etc") || NSS_READS.iter().any(|db| under(path, db));
        if writes || (OPENS.contains(&call) && !system_read) {
            found.push(line.trim().to_string());
        }
    }
    found
}

/// A binary built beside `forgectl` in this target directory, built now if
/// the workspace build did not leave it there.
fn sibling_binary(name: &str, package: &str) -> PathBuf {
    let forgectl = PathBuf::from(&*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak());
    let path = forgectl.with_file_name(name);
    if !path.exists() {
        let mut args = vec!["build", "-p", package, "--bin", name];
        if forgectl.to_string_lossy().contains("/release/") {
            args.push("--release");
        }
        let status = Command::new(env!("CARGO")).args(&args).status().unwrap();
        assert!(status.success(), "cargo {args:?} failed");
    }
    path
}

fn strace_works() -> bool {
    Command::new("strace")
        .args(["-f", "-qq", "-o", "/dev/null", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Docker answers and has the step image, so no pull is needed.
fn alpine_present() -> bool {
    Command::new("docker")
        .args(["image", "inspect", "alpine:3"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

struct Scratch {
    root: PathBuf,
    home: PathBuf,
    traces: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let root = PathBuf::from(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!("unprivileged-strace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let traces = root.join("traces");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&traces).unwrap();
        Scratch { root, home, traces }
    }

    fn bin(&self) -> PathBuf {
        self.home.join(".local/bin")
    }

    /// `program` with only the user-mode environment: `HOME` and the XDG
    /// base directories under the scratch home, no `TMPDIR`, no
    /// `XDG_RUNTIME_DIR`.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>, trace: &str) -> Command {
        let mut cmd = Command::new("strace");
        cmd.args(["-f", "-qq", "-e", "trace=%file", "-o"])
            .arg(self.traces.join(format!("{trace}.trace")))
            .arg(program)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/local/bin:/usr/bin:/bin", self.bin().display()),
            )
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"));
        if let Some(host) = std::env::var_os("DOCKER_HOST") {
            cmd.env("DOCKER_HOST", host);
        }
        cmd
    }

    fn socket(&self) -> PathBuf {
        self.home.join(".local/state/flowd/run/flowd.sock")
    }

    fn violations(&self) -> Vec<String> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(&self.traces).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            all.extend(
                root_path_violations(&text)
                    .into_iter()
                    .map(|v| format!("{name}: {v}")),
            );
        }
        all
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ok(out: Output, what: &str) -> String {
    assert!(out.status.success(), "{what} failed:\n{}", text(&out));
    text(&out)
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    ok(out, &format!("git {args:?}"));
}

/// The pid strace is tracing as its direct child.
fn traced_child(strace: &Child) -> Option<u32> {
    let tasks = std::fs::read_dir(format!("/proc/{}/task", strace.id())).ok()?;
    for task in tasks.flatten() {
        let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
        if let Some(pid) = children.split_whitespace().next() {
            return pid.parse().ok();
        }
    }
    None
}

/// Stop the traced flowd with SIGTERM and wait for strace to finish its log.
fn stop(mut strace: Child) {
    if let Some(pid) = traced_child(&strace) {
        // SAFETY: `kill` takes a pid and a signal number and cannot fault.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if strace.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = strace.kill();
    let _ = strace.wait();
}

#[test]
fn a_user_mode_loop_opens_nothing_under_a_root_folder() {
    if !strace_works() {
        forge_test_skip::skipping!("strace is not installed or cannot trace here");
        return;
    }
    if !alpine_present() {
        forge_test_skip::skipping!("no docker, or no alpine:3 image, on this host");
        return;
    }
    let scratch = Scratch::new();
    let flowd = sibling_binary("flowd", "forge-flowd");
    sibling_binary("workctl", "workctl");
    let installer = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("scripts/install-flowd.sh");

    // Install: the default, same-user profile.
    let mut install = scratch.command("bash", "install");
    install
        .arg(&installer)
        .arg("--binary")
        .arg(&flowd)
        .arg("--no-systemctl");
    ok(install.output().unwrap(), "install-flowd.sh");

    let uid = unsafe { libc::getuid() };
    std::fs::write(
        scratch.home.join(".config/flowd/policy.yaml"),
        format!(
            "gate:\n  - uid: {uid}\n    project: \"*\"\n    commands: [merge-feature, set-ci]\n    features: [\"*\"]\n"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(scratch.home.join(".config/forgectl")).unwrap();
    std::fs::write(
        scratch.home.join(".config/forgectl/config.yaml"),
        format!("flowd:\n  socket: {}\n", scratch.socket().display()),
    )
    .unwrap();

    // Start the installed flowd and wait for its socket.
    let log = std::fs::File::create(scratch.root.join("flowd.out")).unwrap();
    let daemon = scratch
        .command(scratch.bin().join("flowd"), "flowd")
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !scratch.socket().exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let started = scratch.socket().exists();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert!(
            started,
            "flowd did not bind {}:\n{}",
            scratch.socket().display(),
            std::fs::read_to_string(scratch.root.join("flowd.out")).unwrap_or_default()
        );
        let repo = scratch.root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(
            repo.join(".forgectl.yaml"),
            "format_version: 1\nci:\n  command: \"true\"\n  image: \"alpine:3\"\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["checkout", "-q", "-b", "feature/smoke"]);
        std::fs::write(repo.join("smoke.txt"), "smoke\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "smoke"]);
        git(&repo, &["checkout", "-q", "main"]);

        let forgectl = scratch.bin().join("forgectl");
        for (n, args) in [
            vec![
                "add-feature",
                "smoke",
                "the loop runs unprivileged",
                "feature/smoke",
            ],
            vec!["set-criteria", "smoke", "--criterion", "it merges"],
            vec!["sync-all", "smoke"],
            vec!["merge-feature", "smoke"],
        ]
        .into_iter()
        .enumerate()
        {
            let out = scratch
                .command(&forgectl, &format!("forgectl-{n}-{}", args[0]))
                .args(&args)
                .current_dir(&repo)
                .output()
                .unwrap();
            let said = ok(out, &format!("forgectl {args:?}"));
            if args[0] == "sync-all" {
                assert!(said.contains("ci=PASS"), "{said}");
            }
            if args[0] == "merge-feature" {
                assert!(said.contains("Merged smoke"), "{said}");
            }
        }
        let status = scratch
            .command(scratch.bin().join("workctl"), "workctl-status")
            .arg("--db")
            .arg(scratch.root.join("repo.plan"))
            .arg("status")
            .current_dir(&repo)
            .output()
            .unwrap();
        ok(status, "workctl status");
    }));
    stop(daemon);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }

    let flowd_trace =
        std::fs::read_to_string(scratch.traces.join("flowd.trace")).unwrap_or_default();
    assert!(
        flowd_trace.contains("\"docker\", \"run\"")
            || flowd_trace.contains("\"docker\", \"create\""),
        "the CI step never reached a container"
    );
    let violations = scratch.violations();
    assert!(
        violations.is_empty(),
        "a user-mode run opened or created a file under a root folder:\n{}",
        violations.join("\n")
    );
}

/// The defeat case for the checker itself: a process that tries to create a
/// file under the root `tmp` folder is caught, though nothing is created
/// (the directory it names does not exist), and read-only system reads are
/// not.
#[test]
fn the_checker_catches_a_root_tmp_create_and_passes_system_reads() {
    let trace = "\
101 openat(AT_FDCWD, \"/etc/ld.so.cache\", O_RDONLY|O_CLOEXEC) = 3
101 openat(AT_FDCWD, \"/run/systemd/userdb/\", O_RDONLY|O_NONBLOCK|O_CLOEXEC|O_DIRECTORY) = -1 ENOENT
101 access(\"/etc/gitconfig\", R_OK) = 0
102 openat(AT_FDCWD, \"/tmp/flowd-env-abc\", O_RDWR|O_CREAT|O_EXCL|O_CLOEXEC, 0600) = 7
102 unlink(\"/tmp/flowd-env-abc\") = 0
103 openat(AT_FDCWD, \"/var/lib/flowd/runs.jsonl\", O_RDONLY) = -1 ENOENT
104 mkdir(\"/run/flowd\", 0750) = -1 EACCES
105 openat(AT_FDCWD, \"/etc/flowd/config.yaml\", O_WRONLY|O_CREAT, 0600) = -1 EACCES
106 openat(AT_FDCWD, \"/home/u/.config/flowd/config.yaml\", O_RDWR|O_CREAT, 0600) = 3
107 openat(AT_FDCWD, \"/etcetera/x\", O_RDWR|O_CREAT, 0600) = 3
";
    let found = root_path_violations(trace);
    let pids: Vec<&str> = found
        .iter()
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(pids, vec!["102", "102", "103", "104", "105"], "{found:#?}");

    if !strace_works() {
        forge_test_skip::skipping!("strace is not installed or cannot trace here");
        return;
    }
    let dir = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("unprivileged-strace-defeat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("defeat.trace");
    let target = format!(
        "/tmp/forge-unprivileged-defeat-{}-absent/x",
        std::process::id()
    );
    let _ = Command::new("strace")
        .args(["-f", "-qq", "-e", "trace=%file", "-o"])
        .arg(&log)
        .args(["sh", "-c", &format!(": > {target}")])
        .output()
        .unwrap();
    let violations = root_path_violations(&std::fs::read_to_string(&log).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        violations.iter().any(|v| v.contains(&target)),
        "{violations:#?}"
    );
}
