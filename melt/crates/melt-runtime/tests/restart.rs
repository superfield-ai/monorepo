//! Restart recovery, end to end. A separate runtime process (this test binary, run again as `helper_runtime_process`)
//! deploys services and is then killed with SIGKILL, so it never stops its containers. A new runtime in the test
//! process must adopt them, or report them dead, or refuse a record that names the wrong process.
//!
//! These tests need root with CAP_SYS_ADMIN, cgroup v2, and overlayfs, like `launcher.rs`. They fail loudly as an
//! ordinary user and never skip.

mod support;

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use melt_runtime::{
    Digest, Error, Exit, Health, HealthCheck, ImageStore, Runtime, RuntimeConfig, ServiceSpec,
};
use support::*;

const READY: &str = "MELT-HELPER-READY";

/// Not a test of its own. When the parent test sets `MELT_HELPER_ROOT`, this runs as the first runtime process:
/// it deploys each digest in `MELT_HELPER_IMAGES` in order as service `MELT_HELPER_NAME`, prints a ready line, and
/// waits to be killed. Without that variable it returns at once.
#[test]
fn helper_runtime_process() {
    let Ok(root) = std::env::var("MELT_HELPER_ROOT") else {
        return;
    };
    let rt = Runtime::open(RuntimeConfig {
        root: PathBuf::from(root),
        cgroup_root: PathBuf::from(std::env::var("MELT_HELPER_CGROUP").unwrap()),
    })
    .unwrap();
    let name = std::env::var("MELT_HELPER_NAME").unwrap();
    for d in std::env::var("MELT_HELPER_IMAGES").unwrap().split(',') {
        rt.deploy(&spec(&name, &Digest::parse(d).unwrap())).unwrap();
    }
    println!("{READY}");
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn spec(name: &str, image: &Digest) -> ServiceSpec {
    let mut s = ServiceSpec::new(name, image.clone(), HealthCheck::http(8080, "/healthz"));
    s.stop_grace = Duration::from_secs(5);
    s
}

struct Host {
    root: PathBuf,
    cgroup: PathBuf,
    layout: TempDir,
    _cgroup: TestCgroup,
    _fs: Tmpfs,
}

impl Host {
    fn new(tag: &str) -> Host {
        require_root();
        let fs = Tmpfs::new(tag);
        let cgroup = TestCgroup::new(tag);
        Host {
            root: fs.0.join("runtime"),
            cgroup: cgroup.0.clone(),
            layout: TempDir::new(&format!("{tag}-layout")),
            _cgroup: cgroup,
            _fs: fs,
        }
    }

    /// Import an image into the runtime's store, with no runtime open.
    fn add(&self, version: &str) -> Digest {
        let built = write_image(self.layout.path(), &hello_image(version));
        ImageStore::open(self.root.join("images"))
            .unwrap()
            .import_layout(self.layout.path(), &built.reference("hello"))
            .unwrap()
    }

    fn open(&self) -> Runtime {
        Runtime::open(RuntimeConfig {
            root: self.root.clone(),
            cgroup_root: self.cgroup.clone(),
        })
        .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Run a first runtime process that deploys `images` in order, then kill it with SIGKILL.
    fn deploy_in_a_runtime_that_dies(&self, name: &str, images: &[&Digest]) {
        let mut child: Child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "helper_runtime_process",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("MELT_HELPER_ROOT", &self.root)
            .env("MELT_HELPER_CGROUP", &self.cgroup)
            .env("MELT_HELPER_NAME", name)
            .env(
                "MELT_HELPER_IMAGES",
                images
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = child.stdout.take().unwrap();
        let ready = BufReader::new(out)
            .lines()
            .map_while(Result::ok)
            // libtest prints "test helper_runtime_process ... " with no newline before the test runs, so the ready
            // marker arrives at the end of that line.
            .any(|l| l.ends_with(READY));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready, "the helper runtime never reported its deploys done");
    }

    fn state_path(&self, name: &str) -> PathBuf {
        self.root.join("services").join(format!("{name}.json"))
    }

    fn state(&self, name: &str) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.state_path(name)).unwrap()).unwrap()
    }

    fn edit_state(&self, name: &str, f: impl FnOnce(&mut serde_json::Value)) {
        let mut v = self.state(name);
        f(&mut v);
        fs::write(self.state_path(name), serde_json::to_vec(&v).unwrap()).unwrap();
    }

    fn container_cgroups(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.cgroup)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect()
    }
}

fn info(rt: &Runtime, name: &str) -> HashMap<String, String> {
    let (status, body) = rt
        .with_container(name, |c| c.http_get(8080, "/info", Duration::from_secs(5)))
        .unwrap()
        .unwrap();
    assert_eq!(status, 200, "{body}");
    body.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn alive(pid: i32) -> bool {
    // A zombie still answers kill(0), so look at the state too.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| {
            !s.rsplit_once(')')
                .is_some_and(|(_, r)| r.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

fn start_time(pid: u32) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = stat.rsplit_once(')').unwrap().1;
    rest.split_whitespace().nth(19).unwrap().parse().unwrap()
}

fn recorded_pid(host: &Host, name: &str) -> i32 {
    host.state(name)["container"]["pid"].as_i64().unwrap() as i32
}

#[test]
fn a_restarted_runtime_adopts_health_checks_replaces_and_rolls_back() {
    let host = Host::new("adopt");
    let a = host.add("a");
    let b = host.add("b");
    // The first runtime deploys a, then b, so `previous` is a before the restart.
    host.deploy_in_a_runtime_that_dies("svc", &[&a, &b]);
    let pid_b = recorded_pid(&host, "svc");
    assert!(
        alive(pid_b),
        "killing the runtime leaves its container running"
    );

    let rt = host.open();
    let status = rt.status("svc").unwrap();
    assert!(status.adopted, "the container is adopted, not restarted");
    assert_eq!(status.pid, Some(pid_b));
    assert_eq!(status.health, Health::Healthy);
    assert_eq!(
        (status.current.as_ref(), status.previous.as_ref()),
        (Some(&b), Some(&a))
    );
    assert_eq!(info(&rt, "svc")["version"], "b");

    // Rollback state from before the restart survived it, and an adopted container can be replaced.
    let back = rt.rollback("svc").unwrap();
    assert_eq!(
        (back.digest.clone(), back.previous.clone()),
        (a.clone(), Some(b.clone()))
    );
    assert_eq!(info(&rt, "svc")["version"], "a");
    assert!(
        !alive(pid_b),
        "the adopted container was stopped when it was replaced"
    );
    assert_eq!(
        host.container_cgroups().len(),
        1,
        "only the new container has a cgroup"
    );

    let forward = rt.deploy(&spec("svc", &b)).unwrap();
    assert_eq!(forward.previous, Some(a.clone()));
    assert_eq!(info(&rt, "svc")["version"], "b");
    assert_eq!(rt.stop("svc").unwrap(), Exit::Code(0));
    assert!(host.container_cgroups().is_empty());
}

#[test]
fn an_adopted_service_is_stopped_and_restarted() {
    let host = Host::new("stop");
    let a = host.add("a");
    host.deploy_in_a_runtime_that_dies("svc", &[&a]);
    let pid = recorded_pid(&host, "svc");

    let rt = host.open();
    assert!(rt.status("svc").unwrap().adopted);
    // PID 1 is no longer this process's child, so its exit status went to whoever reaped it.
    assert_eq!(rt.stop("svc").unwrap(), Exit::Unobserved);
    assert!(!alive(pid));
    assert!(host.container_cgroups().is_empty());
    assert!(
        host.state("svc")["container"].is_null(),
        "the record is cleared on stop"
    );

    let again = rt.restart("svc").unwrap();
    assert_eq!(again.digest, a);
    assert_eq!(info(&rt, "svc")["version"], "a");
    assert_eq!(rt.stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_container_killed_while_the_runtime_was_down_is_reported_and_restarted() {
    let host = Host::new("dead");
    let a = host.add("a");
    host.deploy_in_a_runtime_that_dies("svc", &[&a]);
    let pid = recorded_pid(&host, "svc");
    // Kill the container while no runtime runs.
    let cgroups = host.container_cgroups();
    assert_eq!(cgroups.len(), 1);
    fs::write(cgroups[0].join("cgroup.kill"), "1").unwrap();
    while alive(pid) {
        std::thread::sleep(Duration::from_millis(20));
    }

    let rt = host.open();
    let status = rt.status("svc").unwrap();
    assert_eq!(status.health, Health::Stopped);
    assert!(!status.adopted);
    let note = status.note.unwrap_or_default();
    assert!(note.contains("ended while the runtime was down"), "{note}");
    assert_eq!(status.current.as_ref(), Some(&a), "the digests survive");
    assert!(
        host.container_cgroups().is_empty(),
        "the dead container's cgroup is removed"
    );

    let restarted = rt.restart("svc").unwrap();
    assert_eq!(restarted.digest, a);
    assert_eq!(rt.status("svc").unwrap().health, Health::Healthy);
    assert_eq!(info(&rt, "svc")["version"], "a");
    assert_eq!(rt.stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_state_file_naming_a_reused_or_foreign_pid_is_refused() {
    let host = Host::new("refuse");
    let a = host.add("a");
    host.deploy_in_a_runtime_that_dies("svc", &[&a]);
    let pid = recorded_pid(&host, "svc");

    // Reused: the recorded number is the container's, but the start time is not, as if the number came back.
    host.edit_state("svc", |v| {
        let t = v["container"]["start_time"].as_u64().unwrap();
        v["container"]["start_time"] = (t + 1).into();
    });
    {
        let rt = host.open();
        let status = rt.status("svc").unwrap();
        assert!(!status.adopted);
        assert_eq!(status.health, Health::Stopped);
        let note = status.note.unwrap_or_default();
        assert!(note.contains("reused or the record is foreign"), "{note}");
        assert!(alive(pid), "a refused process is never signalled");
        rt.detach();
    }

    // Foreign: the record names a live process outside the container, with its true start time.
    let mut sleeper = Command::new("sleep").arg("600").spawn().unwrap();
    let sleeper_pid = sleeper.id();
    {
        let rt = host.open();
        // A restart sweeps the leftover container of the refused record, then deploys a new one.
        rt.restart("svc").unwrap();
        assert!(
            !alive(pid),
            "the leftover container in the service's own cgroup is swept"
        );
        rt.detach();
    }
    host.edit_state("svc", |v| {
        v["container"]["pid"] = sleeper_pid.into();
        v["container"]["start_time"] = start_time(sleeper_pid).into();
    });
    {
        let rt = host.open();
        let status = rt.status("svc").unwrap();
        assert!(!status.adopted);
        let note = status.note.unwrap_or_default();
        assert!(note.contains("is not the container's PID 1"), "{note}");
        drop(rt);
    }
    assert!(
        alive(sleeper_pid as i32),
        "the foreign process is untouched"
    );
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();

    let rt = host.open();
    rt.restart("svc").unwrap();
    assert_eq!(
        host.container_cgroups().len(),
        1,
        "the detached leftover was swept"
    );
    assert_eq!(rt.stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_state_file_others_can_write_is_refused_and_one_runtime_holds_a_root() {
    let host = Host::new("forged");
    let a = host.add("a");
    {
        let rt = host.open();
        rt.deploy(&spec("svc", &a)).unwrap();
        // A second runtime on the same root would adopt the same containers.
        match Runtime::open(RuntimeConfig {
            root: host.root.clone(),
            cgroup_root: host.cgroup.clone(),
        }) {
            Err(Error::Host(m)) => assert!(m.contains("another runtime holds"), "{m}"),
            Err(e) => panic!("expected the lock to refuse, got {e}"),
            Ok(_) => panic!("two runtimes opened one root"),
        }
        let mode = fs::metadata(host.state_path("svc")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600, "state files are owner-only");
        assert_eq!(
            fs::metadata(host.root.join("services"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        rt.stop("svc").unwrap();
    }
    fs::set_permissions(host.state_path("svc"), fs::Permissions::from_mode(0o666)).unwrap();
    let rt = host.open();
    match rt.status("svc") {
        Err(Error::Service(m)) => assert!(m.contains("lets others write"), "{m}"),
        other => panic!("expected a refused state file, got {other:?}"),
    }
    drop(rt);
    // A field this version does not know is refused too.
    fs::set_permissions(host.state_path("svc"), fs::Permissions::from_mode(0o600)).unwrap();
    host.edit_state("svc", |v| v["cgroup_path"] = "/sys/fs/cgroup".into());
    let rt = host.open();
    assert!(matches!(rt.status("svc"), Err(Error::Service(_))));
}

/// Any thread of the host process may fork while a runtime is open: another runtime launching a container, or a
/// `Command::spawn`. The child holds a copy of every descriptor until it calls `execve`. The root lock must not
/// live in that copy, or a dropped runtime would keep its root locked until some unrelated child execs. Here the
/// child is held between fork and exec on purpose, so the test needs no timing.
#[test]
fn a_child_forked_while_the_runtime_ran_does_not_keep_its_root_locked() {
    use std::os::unix::process::CommandExt;

    let host = Host::new("forked");
    let rt = host.open();
    let pipe = || {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe2 writes.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        fds
    };
    let [forked_r, forked_w] = pipe();
    let [release_r, release_w] = pipe();
    let spawner = std::thread::spawn(move || {
        let mut cmd = Command::new("/bin/true");
        // SAFETY: the hook makes only async-signal-safe calls: one write and one read on inherited pipes.
        unsafe {
            cmd.pre_exec(move || {
                let mut b = 1u8;
                libc::write(forked_w, (&b as *const u8).cast(), 1);
                libc::read(release_r, (&mut b as *mut u8).cast(), 1);
                Ok(())
            });
        }
        cmd.status().unwrap()
    });
    // The child now exists and holds a copy of every descriptor this process had when it forked.
    let mut b = 0u8;
    // SAFETY: a one-byte read into a local.
    assert_eq!(
        unsafe { libc::read(forked_r, (&mut b as *mut u8).cast(), 1) },
        1
    );
    drop(rt);
    let reopened = Runtime::open(RuntimeConfig {
        root: host.root.clone(),
        cgroup_root: host.cgroup.clone(),
    });
    // Let the child exec before any assertion can fail.
    // SAFETY: a one-byte write from a local, then closing descriptors this test owns.
    unsafe {
        libc::write(release_w, (&b as *const u8).cast(), 1);
    }
    assert!(spawner.join().unwrap().success());
    for fd in [forked_r, forked_w, release_r, release_w] {
        // SAFETY: each descriptor was opened above and is closed once.
        unsafe { libc::close(fd) };
    }
    let reopened = reopened.unwrap_or_else(|e| panic!("{e}"));
    // The lock still refuses a second runtime while the first one lives.
    match Runtime::open(RuntimeConfig {
        root: host.root.clone(),
        cgroup_root: host.cgroup.clone(),
    }) {
        Err(Error::Host(m)) => assert!(m.contains("another runtime holds"), "{m}"),
        Err(e) => panic!("expected the lock to refuse, got {e}"),
        Ok(_) => panic!("two runtimes opened one root"),
    }
    drop(reopened);
    drop(host.open());
}

/// A container starts with only its stdio. A descriptor the host process left open without close-on-exec, and the
/// runtime's root lock, never reach it.
#[test]
fn a_container_inherits_no_descriptor_but_its_stdio() {
    let host = Host::new("fds");
    let a = host.add("a");
    let marker = host.layout.path().join("leaked-marker");
    fs::write(&marker, b"x").unwrap();
    let path = std::ffi::CString::new(marker.to_str().unwrap()).unwrap();
    // Deliberately without O_CLOEXEC, as a careless host library might open a file.
    // SAFETY: a valid C string and plain flags.
    let leaked = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY) };
    assert!(leaked >= 0);
    let rt = host.open();
    rt.deploy(&spec("svc", &a)).unwrap();
    let pid = recorded_pid(&host, "svc");
    let targets: Vec<(String, PathBuf)> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read_link(e.path()).unwrap_or_default(),
            )
        })
        .collect();
    rt.stop("svc").unwrap();
    // SAFETY: the descriptor was opened above and is closed once.
    unsafe { libc::close(leaked) };
    let lock = host.root.join("lock");
    for (fd, target) in &targets {
        assert!(
            *target != marker && *target != lock,
            "the container's fd {fd} is {}",
            target.display()
        );
    }
    // Only stdio and the sockets the hello-service opened itself.
    for (fd, target) in &targets {
        let n: i32 = fd.parse().unwrap();
        assert!(
            n <= 2 || target.to_string_lossy().starts_with("socket:"),
            "the container's fd {fd} is {}",
            target.display()
        );
    }
}
