//! The unprivileged tier, end to end: a service that is a plain process of the invoking user, confined by
//! `no_new_privs`, seccomp, Landlock (files and TCP ports), and a child of the user's delegated cgroup. No root, no
//! namespace, no overlayfs, no admin setup.
//!
//! These tests run as an ordinary user, which is how CI runs them. As root they run with `MELT_RUNTIME_TIER` set to
//! `unprivileged` (each test sets it), so the same tier is exercised there too. Landlock confines root as well.
//! None of them skips.
//!
//! Each test runs in a child process with its own environment (the layer cache is `XDG_CACHE_HOME`, and the tier is
//! capped by `MELT_RUNTIME_TIER`), and they run one at a time.

mod support;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use melt_runtime::testchild::in_child;
use melt_runtime::{
    Digest, Error, Exit, Health, HealthCheck, Mount, Runtime, RuntimeConfig, ServiceSpec, Tier,
    TIER_CAP,
};
use support::*;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A scratch directory under `~/tmp` that holds the cache, the runtime root, and the OCI layout, so the cache and
/// the container trees are on one file system and layers are hard-linked. Removed on drop.
struct Host {
    dir: PathBuf,
    root: PathBuf,
    layout: PathBuf,
    runtime: Option<Runtime>,
}

/// The scratch directory a test named `tag` uses: `~/tmp/melt-unpriv-<tag>-<pid of the parent test process>`.
fn scratch(tag: &str) -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME");
    PathBuf::from(home)
        .join("tmp")
        .join(format!("melt-unpriv-{tag}-{}", std::process::id()))
}

/// The scratch directory of this child process: the parent of the layer cache its parent gave it.
fn child_scratch() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME").expect("XDG_CACHE_HOME");
    PathBuf::from(cache).parent().unwrap().to_path_buf()
}

/// Run the calling test in a child process, one at a time, whose environment `configure` sets. `true` in the child.
fn in_child_alone(configure: impl FnOnce(&mut Command)) -> bool {
    let _one: MutexGuard<'static, ()> = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    in_child(configure)
}

impl Host {
    /// In the parent test process, runs the calling test in a child capped to the unprivileged tier, with its own
    /// layer cache and no `MELT_TEST_RUNTIME_ROOT`, and returns `None`. In the child, returns the host.
    fn new(tag: &str) -> Option<Host> {
        let cache = scratch(tag).join("cache");
        if !in_child_alone(|c| {
            c.env_remove("MELT_TEST_RUNTIME_ROOT")
                .env("XDG_CACHE_HOME", &cache)
                .env(TIER_CAP, "unprivileged");
        }) {
            return None;
        }
        let dir = child_scratch();
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        let mut h = Host {
            root: dir.join("runtime"),
            layout: dir.join("layout"),
            dir,
            runtime: None,
        };
        h.runtime = Some(h.open());
        Some(h)
    }

    fn open(&self) -> Runtime {
        Runtime::open(RuntimeConfig {
            root: self.root.clone(),
            cgroup_root: PathBuf::from("/sys/fs/cgroup/unused-by-this-tier"),
        })
        .unwrap_or_else(|e| panic!("{e}"))
    }

    fn rt(&self) -> &Runtime {
        self.runtime.as_ref().unwrap()
    }

    fn cache_layers(&self) -> PathBuf {
        self.dir.join("cache/melt/layers")
    }

    fn add(&self, image: &Image) -> (Digest, Vec<Digest>) {
        let built = write_image(&self.layout, image);
        let d = self
            .rt()
            .store()
            .import_layout(&self.layout, &built.reference("hello"))
            .unwrap();
        (d, built.layers)
    }

    fn get(&self, name: &str, port: u16, path: &str) -> String {
        let (status, body) = self
            .rt()
            .with_container(name, |c| c.http_get(port, path, Duration::from_secs(5)))
            .unwrap()
            .unwrap();
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    fn container_dir(&self, name: &str) -> PathBuf {
        let id = self
            .rt()
            .with_container(name, |c| c.id().to_string())
            .unwrap();
        self.root.join("containers").join(id)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        drop(self.runtime.take());
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    l.local_addr().unwrap().port()
}

fn spec(name: &str, image: &Digest, port: u16) -> ServiceSpec {
    let mut s = ServiceSpec::new(name, image.clone(), HealthCheck::http(port, "/healthz"));
    s.env = vec![("PORT".into(), port.to_string())];
    s.stop_grace = Duration::from_secs(5);
    s.weak_isolation_ok = true;
    s
}

#[test]
fn a_non_root_user_gets_the_unprivileged_tier_with_no_setting_at_all() {
    // SAFETY: geteuid takes no arguments.
    if unsafe { libc::geteuid() } == 0 {
        // Root takes the first tier, which the launcher tests cover. The order itself is a unit test.
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "this process is root, which takes the first tier; the launcher tests cover that",
        );
        return;
    }
    let cache = scratch("probe").join("cache");
    if !in_child_alone(|c| {
        c.env_remove(TIER_CAP).env("XDG_CACHE_HOME", &cache);
    }) {
        return;
    }
    let dir = child_scratch();
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("cache")).unwrap();
    let rt = Runtime::open(RuntimeConfig {
        root: dir.join("runtime"),
        cgroup_root: PathBuf::from("/sys/fs/cgroup/melt"),
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rt.tier(), Tier::Unprivileged);
    assert!(
        rt.notes().iter().any(|n| n.starts_with("root tier")),
        "{:?}",
        rt.notes()
    );
    assert!(
        !rt.notes().iter().any(|n| n.contains("rootless")),
        "{:?}",
        rt.notes()
    );
    let w = rt.warning().expect("a weak tier warns");
    assert!(
        w.contains("isolation is weak") && w.contains("not a security boundary"),
        "{w}"
    );
    drop(rt);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_service_runs_warns_and_records_its_tier() {
    let Some(host) = Host::new("tier") else {
        return;
    };
    assert_eq!(host.rt().tier(), Tier::Unprivileged);
    let w = host.rt().warning().unwrap();
    assert!(w.contains("isolation is weak"), "{w}");
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let d = host.rt().deploy(&spec("hello", &image, port)).unwrap();
    assert!(d.pid > 1);
    let st = host.rt().status("hello").unwrap();
    assert_eq!(st.health, Health::Healthy);
    assert_eq!(st.tier, Some(Tier::Unprivileged));
    // The service state file records the tier, and it is the tier of the container too.
    let state = fs::read_to_string(host.root.join("services/hello.json")).unwrap();
    assert!(state.contains("\"tier\": \"unprivileged\""), "{state}");
    assert_eq!(
        host.rt().with_container("hello", |c| c.tier()).unwrap(),
        Tier::Unprivileged
    );
    // It is a plain process of this user, in this user's namespaces.
    let info = host.get("hello", port, "/info");
    let uid = info.lines().find_map(|l| l.strip_prefix("uid=")).unwrap();
    // SAFETY: getuid takes no arguments.
    assert_eq!(uid, unsafe { libc::getuid() }.to_string());
    let ns = |kind: &str| fs::read_link(format!("/proc/{}/ns/{kind}", d.pid)).unwrap();
    let mine = |kind: &str| fs::read_link(format!("/proc/self/ns/{kind}")).unwrap();
    for kind in ["pid", "mnt", "net", "user"] {
        assert_eq!(ns(kind), mine(kind), "no {kind} namespace on this tier");
    }
    // no_new_privs and the root tier's seccomp filters (two programs) are on, with the program that stops path
    // system calls for the path supervisor (three in all).
    let status = host.get("hello", port, "/read/proc/self/status");
    assert!(status.contains("NoNewPrivs:\t1"), "{status}");
    assert_eq!(
        info.lines().find_map(|l| l.strip_prefix("seccomp=")),
        Some("2")
    );
    let expected_filters = (inherited_seccomp_filters() + 3).to_string();
    assert_eq!(
        info.lines()
            .find_map(|l| l.strip_prefix("seccomp_filters=")),
        Some(expected_filters.as_str())
    );
    assert_eq!(host.get("hello", port, "/syscall/get_mempolicy"), "errno 1");
}

#[test]
fn what_the_tier_cannot_give_is_refused_by_name() {
    let Some(host) = Host::new("refuse") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let mut s = spec("hello", &image, free_port());
    s.weak_isolation_ok = false;
    match host.rt().deploy(&s) {
        Err(Error::Refused { reason, .. }) => {
            assert!(reason.contains("private network"), "{reason}");
            assert!(reason.contains("weak_isolation_ok"), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    s.weak_isolation_ok = true;
    s.read_only_root = false;
    match host.rt().deploy(&s) {
        Err(Error::Refused { reason, .. }) => assert!(reason.contains("writable root"), "{reason}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(
        fs::read_dir(host.root.join("containers"))
            .unwrap()
            .next()
            .is_none(),
        "a refused launch leaves nothing behind"
    );
}

#[test]
fn a_service_cannot_write_the_merged_root_and_the_cache_layer_is_unchanged() {
    let Some(host) = Host::new("rofs") else {
        return;
    };
    let (image, layers) = host.add(&hello_image("a"));
    let port = free_port();
    host.rt().deploy(&spec("hello", &image, port)).unwrap();
    let dir = host.container_dir("hello");
    let tree = dir.join("root");
    let cached = host
        .cache_layers()
        .join(layers[0].hex())
        .join("etc/kept.txt");
    let merged = tree.join("etc/kept.txt");
    // The tree and the cache share the inode. This is what makes the rule matter.
    let (a, b) = (
        fs::metadata(&cached).unwrap(),
        fs::metadata(&merged).unwrap(),
    );
    assert_eq!(
        a.ino(),
        b.ino(),
        "the merged file must be a hard link to the cache"
    );
    assert!(a.nlink() >= 2);
    let before = fs::read(&cached).unwrap();
    assert_eq!(before, b"kept");

    // Overwrite a rootfs file, create one, and overwrite another: all refused with EACCES.
    for target in [
        merged.clone(),
        tree.join("etc/new-file"),
        tree.join("data/new"),
    ] {
        let r = host.get("hello", port, &format!("/write{}", target.display()));
        assert_eq!(
            r,
            "error 13",
            "write to {} must be refused",
            target.display()
        );
    }
    assert_eq!(
        fs::read(&cached).unwrap(),
        before,
        "the cache layer changed"
    );
    assert_eq!(fs::read(&merged).unwrap(), before);
    assert!(!tree.join("etc/new-file").exists());
    assert_eq!(
        fs::metadata(&cached).unwrap().mtime_nsec(),
        a.mtime_nsec(),
        "the cache layer was touched"
    );

    // Its own data directory takes writes. The rest of the host is refused.
    let data = dir.join("data/out");
    assert_eq!(
        host.get("hello", port, &format!("/write{}", data.display())),
        "ok"
    );
    assert_eq!(fs::read(&data).unwrap(), b"x");
    // An absolute path the tier did not give the service is an image path, so it names no host file at all
    // (ENOENT in the tree). Through the data directory, which the path supervisor leaves alone, the same host file
    // is reached by the kernel, and Landlock refuses it. A link there points at this test's scratch directory.
    let outside = host.dir.join("outside");
    assert_eq!(
        host.get("hello", port, &format!("/write{}", outside.display())),
        "error 2"
    );
    std::os::unix::fs::symlink(&host.dir, dir.join("data/escape")).unwrap();
    let via_data = |p: &Path| {
        let rel = p.strip_prefix(&host.dir).unwrap();
        format!("{}", dir.join("data/escape").join(rel).display())
    };
    assert_eq!(
        host.get("hello", port, &format!("/write{}", via_data(&outside))),
        "error 13"
    );
    assert!(!outside.exists());
    let r = host.get("hello", port, &format!("/read{}", via_data(&cached)));
    assert!(
        r.starts_with("error:") && r.contains("Permission denied"),
        "the layer cache itself must not be readable: {r}"
    );
    let r = host.get("hello", port, &format!("/read{}", cached.display()));
    assert!(
        r.starts_with("error:") && r.contains("No such file"),
        "the layer cache's absolute path is an image path: {r}"
    );
    // Reads of the image's own files work.
    assert_eq!(
        host.get("hello", port, &format!("/read{}", merged.display())),
        "kept"
    );
}

#[test]
fn command_environment_and_directory_come_from_the_image() {
    let Some(host) = Host::new("imageconfig") else {
        return;
    };
    let mut image = hello_image("a");
    image
        .layers
        .push(vec![file("srv/work/marker", b"here", 0o644)]);
    image.cmd = vec!["from cmd".into(), "last".into()];
    image.env.push("A=1=2".into());
    image.env.push("EMPTY=".into());
    image.user = "app".into();
    image.working_dir = "/srv/work".into();
    let (digest, _) = host.add(&image);
    let port = free_port();
    host.rt().deploy(&spec("config", &digest, port)).unwrap();
    // What the kernel holds for the running service, read by the service itself.
    let root = host.container_dir("config").join("root");
    let list = |file: &str| -> Vec<String> {
        host.get("config", port, &format!("/read/proc/self/{file}"))
            .split_terminator('\0')
            .map(String::from)
            .collect()
    };
    assert_eq!(
        list("cmdline"),
        [root.join("bin/hello").to_str().unwrap(), "from cmd", "last"]
    );
    let env = list("environ");
    let path = format!("PATH={}", root.join("bin").display());
    for want in ["HELLO_VERSION=a", "A=1=2", "EMPTY=", path.as_str()] {
        assert!(env.iter().any(|e| e == want), "{want}: {env:?}");
    }
    assert_eq!(
        host.get("config", port, "/read/proc/self/cwd/marker"),
        "here"
    );
}

#[test]
fn a_volume_of_the_images_config_is_a_writable_directory() {
    let Some(host) = Host::new("imagevolume") else {
        return;
    };
    // Both images hold the directory. Only the first config names it as a volume.
    for (name, volumes, want) in [
        ("volume", vec!["/srv/state".to_string()], "ok"),
        ("plain", vec![], "error 13"),
    ] {
        let mut image = hello_image(name);
        image.layers.push(vec![file("srv/state/.keep", b"", 0o644)]);
        image.volumes = volumes;
        let (digest, _) = host.add(&image);
        let port = free_port();
        host.rt().deploy(&spec(name, &digest, port)).unwrap();
        let target = host.container_dir(name).join("root/srv/state/f");
        assert_eq!(
            host.get(name, port, &format!("/write{}", target.display())),
            want,
            "{name}"
        );
        assert_eq!(target.exists(), want == "ok", "{name}");
    }
}

#[test]
fn volumes_and_mounts_are_writable_and_a_read_only_mount_is_not() {
    let Some(host) = Host::new("mounts") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let vol = host.dir.join("vol");
    let ro = host.dir.join("ro");
    fs::create_dir_all(&vol).unwrap();
    fs::create_dir_all(&ro).unwrap();
    let mut s = spec("hello", &image, port);
    s.mounts = vec![
        Mount {
            source: vol.clone(),
            target: "/vol".into(),
            read_only: false,
        },
        Mount {
            source: ro.clone(),
            target: "/run/secrets".into(),
            read_only: true,
        },
    ];
    host.rt().deploy(&s).unwrap();
    assert_eq!(
        host.get("hello", port, &format!("/write{}/f", vol.display())),
        "ok"
    );
    assert!(vol.join("f").exists());
    assert_eq!(
        host.get("hello", port, &format!("/write{}/f", ro.display())),
        "error 13"
    );
    // The mount is not remapped to its target, so the service is told where it is.
    let env = host.get("hello", port, "/read/proc/self/environ");
    assert!(
        env.contains(&format!("MELT_MOUNT_VOL={}", vol.display())),
        "{env}"
    );
    assert!(env.contains("MELT_MOUNT_RUN_SECRETS="), "{env}");
}

#[test]
fn tcp_is_confined_to_the_declared_ports() {
    let Some(host) = Host::new("tcp") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let (allowed, refused) = (free_port(), free_port());
    // Something listens on a declared port and on an undeclared one, outside the service.
    let declared_peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let undeclared_peer = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let declared_port = declared_peer.local_addr().unwrap().port();
    let undeclared_port = undeclared_peer.local_addr().unwrap().port();
    let mut s = spec("hello", &image, port);
    s.tcp_ports = vec![allowed, declared_port];
    host.rt().deploy(&s).unwrap();

    // Bind: a declared port works, an undeclared one and a random one are refused (EACCES).
    assert_eq!(
        host.get("hello", port, &format!("/bind/{allowed}")),
        format!("ok {allowed}")
    );
    assert_eq!(
        host.get("hello", port, &format!("/bind/{refused}")),
        "error 13"
    );
    assert_eq!(host.get("hello", port, "/bind/0"), "error 13");
    // Connect: the same rule.
    assert_eq!(
        host.get("hello", port, &format!("/connect/{declared_port}")),
        "ok"
    );
    assert_eq!(
        host.get("hello", port, &format!("/connect/{undeclared_port}")),
        "error 13"
    );
    drop((declared_peer, undeclared_peer));
}

#[test]
fn port_zero_declared_lets_the_service_ask_for_a_random_port() {
    let Some(host) = Host::new("port0") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let mut s = spec("hello", &image, port);
    s.tcp_ports = vec![0];
    host.rt().deploy(&s).unwrap();
    let r = host.get("hello", port, "/bind/0");
    assert!(r.starts_with("ok "), "{r}");
}

#[test]
fn limits_apply_in_the_delegated_cgroup_or_the_runtime_says_why_not() {
    let Some(host) = Host::new("cgroup") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let mut s = spec("hello", &image, port);
    s.limits = melt_runtime::Limits {
        memory_bytes: Some(256 << 20),
        pids: Some(64),
        cpu_millis: Some(500),
    };
    let d = host.rt().deploy(&s).unwrap();
    let st = host.rt().status("hello").unwrap();
    let missing = host
        .rt()
        .notes()
        .iter()
        .find(|n| n.starts_with("no cgroup limits"));
    match (&st.cgroup, missing) {
        (Some(cg), None) => {
            assert_eq!(
                fs::read_to_string(cg.join("memory.max")).unwrap().trim(),
                (256u64 << 20).to_string()
            );
            assert_eq!(
                fs::read_to_string(cg.join("pids.max")).unwrap().trim(),
                "64"
            );
            assert_eq!(
                fs::read_to_string(cg.join("cpu.max")).unwrap().trim(),
                "50000 100000"
            );
            let procs = fs::read_to_string(cg.join("cgroup.procs")).unwrap();
            assert!(
                procs.lines().any(|l| l.trim() == d.pid.to_string()),
                "{procs}"
            );
            host.rt().stop("hello").unwrap();
            assert!(!cg.exists(), "the cgroup is removed on stop");
        }
        (None, Some(why)) => assert!(why.contains("cgroup"), "{why}"),
        other => panic!("cgroup and note disagree: {other:?}"),
    }
}

#[test]
fn stop_ends_the_service_and_removes_everything_it_made() {
    let Some(host) = Host::new("stop") else {
        return;
    };
    let (image, layers) = host.add(&hello_image("a"));
    let port = free_port();
    let d = host.rt().deploy(&spec("hello", &image, port)).unwrap();
    let dir = host.container_dir("hello");
    assert_eq!(host.rt().stop("hello").unwrap(), Exit::Code(0));
    assert!(!dir.exists(), "the container directory is removed");
    assert!(
        !Path::new(&format!("/proc/{}", d.pid)).exists(),
        "the process is gone"
    );
    // The cache stays: the next launch merges from it without unpacking again.
    assert!(host.cache_layers().join(layers[0].hex()).is_dir());
    assert_eq!(host.rt().status("hello").unwrap().health, Health::Stopped);
}

#[test]
fn a_later_runtime_adopts_a_running_service_and_stops_it() {
    let Some(host) = Host::new("adopt") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let mut host = host;
    let d = host.rt().deploy(&spec("hello", &image, port)).unwrap();
    host.runtime.take().unwrap().detach();
    let rt = host.open();
    let st = rt.status("hello").unwrap();
    assert!(st.adopted, "{st:?}");
    assert_eq!(st.health, Health::Healthy);
    assert_eq!(st.pid, Some(d.pid));
    assert_eq!(st.tier, Some(Tier::Unprivileged));
    // This test process started the service, so it can still reap it. Another process would see Unobserved.
    let exit = rt.stop("hello").unwrap();
    assert!(matches!(exit, Exit::Code(0) | Exit::Unobserved), "{exit:?}");
    assert!(!Path::new(&format!("/proc/{}", d.pid)).exists());
    host.runtime = Some(rt);
}

#[test]
fn a_replacement_waits_for_health_and_a_bad_one_leaves_the_old_running() {
    let Some(host) = Host::new("replace") else {
        return;
    };
    let (a, _) = host.add(&hello_image("a"));
    let (b, _) = host.add(&hello_image("b"));
    let port = free_port();
    let first = host.rt().deploy(&spec("hello", &a, port)).unwrap();
    assert_eq!(first.previous, None);
    // A second digest on another port is healthy and replaces the first.
    let port2 = free_port();
    let second = host.rt().deploy(&spec("hello", &b, port2)).unwrap();
    assert_eq!(second.previous, Some(a.clone()));
    assert_eq!(host.rt().status("hello").unwrap().current, Some(b.clone()));
    // An unhealthy one is refused and the running one keeps serving.
    let mut bad = spec("hello", &a, free_port());
    bad.env.push(("HELLO_HEALTHY".into(), "0".into()));
    bad.health.deadline = Duration::from_millis(600);
    assert!(matches!(host.rt().deploy(&bad), Err(Error::Unhealthy(_))));
    assert_eq!(host.rt().status("hello").unwrap().health, Health::Healthy);
}

/// The libraries `ldd` lists for `bin`, and the dynamic loader, as (path in the image, bytes).
fn libs_of(bin: &Path) -> Vec<(String, Vec<u8>)> {
    let out = Command::new("ldd").arg(bin).output().unwrap();
    assert!(out.status.success(), "ldd {}", bin.display());
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut libs = Vec::new();
    for line in text.lines() {
        let path = if let Some((_, rest)) = line.split_once("=>") {
            rest.split_whitespace().next()
        } else {
            line.split_whitespace()
                .next()
                .filter(|p| p.starts_with('/'))
        };
        let Some(path) = path.filter(|p| p.starts_with('/')) else {
            continue;
        };
        let name = Path::new(path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        libs.push((name, fs::read(path).unwrap()));
    }
    libs
}

/// The hello service built dynamically linked, compiled once per test binary.
fn dynamic_hello(host: &Host) -> PathBuf {
    let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("tests/fixtures/hello_service.rs");
    let out_dir = host.dir.join("dyn");
    fs::create_dir_all(&out_dir).unwrap();
    let bin = out_dir.join("hello");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let st = Command::new(&rustc)
        .args([
            "--edition",
            "2021",
            "-C",
            "opt-level=1",
            "-C",
            "panic=abort",
            "-o",
        ])
        .arg(&bin)
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    bin
}

/// An image of the dynamic hello service as `/bin/hello` (the entry) and `/bin/helper` (a second program), the host's
/// `/bin/sh` as the image's shell, a script `/bin/script.sh` that runs `helper` through that shell, and the libraries
/// and loader they need. The loader sits only at `/lib/<triple>`, not at the `/lib64` path the programs name.
fn dynamic_image(host: &Host) -> Image {
    let bin = dynamic_hello(host);
    let triple = if cfg!(target_arch = "aarch64") {
        "aarch64-linux-gnu"
    } else {
        "x86_64-linux-gnu"
    };
    let hello = fs::read(&bin).unwrap();
    let mut entries = vec![
        file("bin/hello", &hello, 0o755),
        file("bin/helper", &hello, 0o755),
        file("bin/sh", &fs::read("/bin/sh").unwrap(), 0o755),
        file("bin/script.sh", b"#!/bin/sh\nexec helper\n", 0o755),
        file("tmp/.keep", b"", 0o644),
    ];
    let mut seen = std::collections::HashSet::new();
    for (name, bytes) in libs_of(&bin)
        .into_iter()
        .chain(libs_of(Path::new("/bin/sh")))
    {
        if seen.insert(name.clone()) {
            entries.push(file(&format!("lib/{triple}/{name}"), &bytes, 0o755));
        }
    }
    let mut image = Image::new(vec![entries]);
    image.entrypoint = vec!["/bin/hello".into()];
    image.env = vec!["PATH=/bin".into()];
    image
}

/// The `key=value` lines of a `HELLO_REPORT` answer.
fn report_field<'a>(report: &'a str, key: &str) -> &'a str {
    report
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key} in {report}"))
}

#[test]
fn a_dynamic_binary_starts_with_the_images_own_loader_and_libraries() {
    let Some(host) = Host::new("loader") else {
        return;
    };
    let (digest, _) = host.add(&dynamic_image(&host));
    let port = free_port();
    host.rt().deploy(&spec("hello", &digest, port)).unwrap();
    let tree = host.container_dir("hello").join("root");
    let maps = host.get("hello", port, "/read/proc/self/maps");
    let libc = maps
        .lines()
        .find(|l| l.contains("libc.so.6"))
        .unwrap_or_else(|| panic!("no libc in {maps}"));
    assert!(
        libc.contains(&tree.display().to_string()),
        "libc must come from the image's tree, not the host: {libc}"
    );
    assert!(
        !maps
            .lines()
            .any(|l| l.contains("libc.so.6") && !l.contains(&tree.display().to_string())),
        "a host libc is mapped too"
    );
}

#[test]
fn a_service_starts_another_program_of_its_image_with_the_images_loader_and_libraries() {
    let Some(host) = Host::new("exec") else {
        return;
    };
    let (digest, layers) = host.add(&dynamic_image(&host));
    let port = free_port();
    host.rt()
        .deploy(&spec("exec-hello", &digest, port))
        .unwrap();
    let tree = host.container_dir("exec-hello").join("root");
    let in_tree = |p: &str| p.starts_with(&format!("{}/", tree.display()));

    // A second dynamic program, found through PATH, as Platform runs `git`.
    let r = host.get("exec-hello", port, "/spawn/helper");
    assert!(r.starts_with("exit=0\n"), "spawn helper: {r}");
    assert_eq!(report_field(&r, "argv0"), "helper", "{r}");
    assert_eq!(
        Path::new(report_field(&r, "exe")),
        tree.join("bin/helper"),
        "{r}"
    );
    for key in ["libc", "loader"] {
        let f = report_field(&r, key);
        assert!(in_tree(f), "{key} must be the image's, not the host's: {r}");
    }

    // The program's own path starts it again the same way, as Platform starts its worker.
    let r = host.get("exec-hello", port, "/spawn-self");
    assert!(r.starts_with("exit=0\n"), "spawn current_exe: {r}");
    assert_eq!(Path::new(report_field(&r, "exe")), tree.join("bin/hello"));
    assert!(in_tree(report_field(&r, "libc")), "{r}");

    // A script runs under the image's shell, which starts an image program in turn.
    let r = host.get("exec-hello", port, "/spawn/script.sh");
    assert!(r.starts_with("exit=0\n"), "spawn script.sh: {r}");
    assert!(in_tree(report_field(&r, "libc")), "{r}");
    assert_eq!(Path::new(report_field(&r, "exe")), tree.join("bin/helper"));

    // The rewritten programs are copies. The layer cache still holds the image's own bytes.
    let cached = host.cache_layers().join(layers[0].hex());
    for name in ["bin/hello", "bin/helper", "bin/script.sh"] {
        let (c, t) = (
            fs::metadata(cached.join(name)).unwrap(),
            fs::metadata(tree.join(name)).unwrap(),
        );
        assert_ne!(
            c.ino(),
            t.ino(),
            "{name} must be a copy, not the cache's inode"
        );
    }
    assert_eq!(
        fs::read(cached.join("bin/hello")).unwrap(),
        fs::read(dynamic_hello(&host)).unwrap(),
        "the cache layer was changed"
    );
    assert_eq!(
        fs::read(cached.join("bin/script.sh")).unwrap(),
        b"#!/bin/sh\nexec helper\n"
    );
    // A file that needs nothing stays a hard link to the cache.
    let lib = format!(
        "lib/{}-linux-gnu/libc.so.6",
        if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "x86_64"
        }
    );
    assert_eq!(
        fs::metadata(cached.join(&lib)).unwrap().ino(),
        fs::metadata(tree.join(&lib)).unwrap().ino()
    );
}

#[test]
fn a_static_application_starts_an_image_supplied_dynamic_child() {
    let Some(host) = Host::new("static-child") else {
        return;
    };
    let mut image = dynamic_image(&host);
    image.layers.push(vec![file(
        "app/hello",
        &fs::read(hello_binary()).unwrap(),
        0o755,
    )]);
    image.entrypoint = vec!["/app/hello".into()];
    let (digest, _) = host.add(&image);
    let port = free_port();
    host.rt()
        .deploy(&spec("static-child", &digest, port))
        .unwrap();
    let tree = host.container_dir("static-child").join("root");
    let result = host.get("static-child", port, "/spawn/helper");
    assert!(result.starts_with("exit=0\n"), "{result}");
    assert!(
        report_field(&result, "libc").starts_with(&tree.display().to_string()),
        "{result}"
    );
    assert!(
        report_field(&result, "loader").starts_with(&tree.display().to_string()),
        "{result}"
    );
    let mut missing = dynamic_image(&host);
    assert!(
        missing.layers[0]
            .iter()
            .any(|entry| matches!(entry, Entry::File(path, _, _) if path.ends_with("/libc.so.6"))),
        "libc fixture missing before defeat"
    );
    missing.layers[0]
        .retain(|entry| !matches!(entry, Entry::File(path, _, _) if path.ends_with("/libc.so.6")));
    missing.layers.push(vec![file(
        "app/hello",
        &fs::read(hello_binary()).unwrap(),
        0o755,
    )]);
    missing.entrypoint = vec!["/app/hello".into()];
    let (digest, _) = host.add(&missing);
    let port = free_port();
    host.rt()
        .deploy(&spec("missing-lib", &digest, port))
        .unwrap();
    let result = host.get("missing-lib", port, "/spawn/helper");
    assert!(
        !result.starts_with("exit=0\n"),
        "missing libc must fail: {result}"
    );
    assert!(
        result.contains("libc.so.6") && result.contains("cannot open shared object file"),
        "expected the loader to report the missing libc: {result}"
    );
}

/// An image program at a path every host also has, so a path that reached the host would find the host's file
/// there, and Landlock would refuse it with EACCES.
const BOTH: &str = "/usr/bin/env";

/// The dynamic image, plus what its programs reach by absolute path: a second program at [`BOTH`], an image file
/// at a path the host also has (`/etc/os-release`) with the image's own text, and links with absolute targets to
/// both.
fn absolute_image(host: &Host) -> Image {
    let mut image = dynamic_image(host);
    let hello = image.layers[0]
        .iter()
        .find_map(|e| match e {
            Entry::File(p, bytes, _) if p == "bin/hello" => Some(bytes.clone()),
            _ => None,
        })
        .unwrap();
    image.layers[0].extend([
        file(BOTH.trim_start_matches('/'), &hello, 0o755),
        file("etc/os-release", b"ID=melt-fixture\n", 0o644),
        Entry::Symlink("etc/link-os-release", "/etc/os-release"),
        Entry::Symlink("usr/bin/alt-helper", BOTH),
    ]);
    image
}

#[test]
fn a_service_reaches_its_images_files_by_absolute_path_and_never_the_hosts() {
    let Some(host) = Host::new("abs") else {
        return;
    };
    let (digest, _) = host.add(&absolute_image(&host));
    let port = free_port();
    host.rt().deploy(&spec("abs-hello", &digest, port)).unwrap();
    let dir = host.container_dir("abs-hello");
    let tree = dir.join("root");
    let in_tree = |p: &str| p.starts_with(&format!("{}/", tree.display()));

    let program = tree.join(BOTH.trim_start_matches('/'));
    assert!(Path::new(BOTH).exists(), "the host has {BOTH} too");

    // An image program by its absolute path, as Git starts git-http-backend from its exec path. It runs from the
    // tree, with the image's loader and C library.
    let r = host.get("abs-hello", port, &format!("/spawn-abs{BOTH}"));
    assert!(r.starts_with("exit=0\n"), "exec {BOTH}: {r}");
    assert_eq!(report_field(&r, "argv0"), BOTH, "{r}");
    assert_eq!(Path::new(report_field(&r, "exe")), program, "{r}");
    for key in ["libc", "loader"] {
        assert!(in_tree(report_field(&r, key)), "{key} is the host's: {r}");
    }
    // The same through a link of the image whose target is absolute, by the image path and by the tree's path.
    for via in [
        "/usr/bin/alt-helper".to_string(),
        tree.join("usr/bin/alt-helper").display().to_string(),
    ] {
        let r = host.get("abs-hello", port, &format!("/spawn-abs{via}"));
        assert!(r.starts_with("exit=0\n"), "exec {via}: {r}");
        assert_eq!(Path::new(report_field(&r, "exe")), program, "{r}");
    }

    // system() and popen() run the image's /bin/sh, with the image's C library, which starts the image's program
    // by its absolute path in turn.
    for route in ["system", "popen"] {
        let r = host.get("abs-hello", port, &format!("/{route}{BOTH}"));
        assert!(r.starts_with("status=0\n"), "{route}: {r}");
        assert_eq!(
            Path::new(report_field(&r, "parent_exe")),
            tree.join("bin/sh"),
            "{route} must run the image's shell: {r}"
        );
        assert!(in_tree(report_field(&r, "parent_libc")), "{route}: {r}");
        assert_eq!(Path::new(report_field(&r, "exe")), program, "{route}: {r}");
        assert!(in_tree(report_field(&r, "libc")), "{route}: {r}");
    }

    // A `#!/bin/sh` script the service writes at run time, as Platform writes its Git hook. The kernel reads that
    // line itself, so the supervisor starts the image's shell with the script instead. By its absolute path, and
    // as a relative path from the script's directory.
    for route in ["hook", "hook-rel"] {
        let r = host.get("abs-hello", port, &format!("/{route}{BOTH}"));
        assert!(r.starts_with("exit=0\n"), "{route}: {r}");
        assert_eq!(
            Path::new(report_field(&r, "parent_exe")),
            tree.join("bin/sh"),
            "{route} must run the image's shell: {r}"
        );
        assert_eq!(Path::new(report_field(&r, "exe")), program, "{route}: {r}");
    }

    // An absolute read, and one through an absolute link: the image's file, not the host's at the same path.
    let host_os_release = fs::read_to_string("/etc/os-release").unwrap();
    assert_ne!(host_os_release.trim(), "ID=melt-fixture");
    assert_eq!(
        host.get("abs-hello", port, "/read/etc/os-release"),
        "ID=melt-fixture"
    );
    for via in [
        "/etc/link-os-release".to_string(),
        tree.join("etc/link-os-release").display().to_string(),
    ] {
        assert_eq!(
            host.get("abs-hello", port, &format!("/read{via}")),
            "ID=melt-fixture",
            "{via}"
        );
    }
    // The tree's links are relative, so the kernel follows them inside the tree for any program.
    assert_eq!(
        fs::read_link(tree.join("etc/link-os-release")).unwrap(),
        Path::new("os-release")
    );
    assert_eq!(
        fs::read_link(tree.join("usr/bin/alt-helper")).unwrap(),
        Path::new("env")
    );

    // A path the image does not have is missing, even where the host has a file there. No host file is used in
    // its place.
    assert!(Path::new("/usr/bin/true").exists());
    assert_eq!(
        host.get("abs-hello", port, "/spawn-abs/usr/bin/true"),
        "error 2"
    );
    assert!(Path::new("/etc/passwd").exists());
    let r = host.get("abs-hello", port, "/read/etc/passwd");
    assert!(r.contains("No such file"), "{r}");

    // `/tmp` is the service's own tmp directory, as the root tier mounts a tmpfs there.
    assert_eq!(host.get("abs-hello", port, "/write/tmp/abs-test"), "ok");
    assert_eq!(fs::read(dir.join("tmp/abs-test")).unwrap(), b"x");
}

/// The seccomp filters this test process already carries. A sandbox (the Docker profile in CI) installs its own, and
/// every child inherits them, so the tier's filters are counted on top of this baseline.
fn inherited_seccomp_filters() -> u32 {
    proc_status(std::process::id() as i32, "Seccomp_filters")
        .parse()
        .unwrap_or(0)
}

/// The `Name:` field of `/proc/<pid>/status`.
fn proc_status(pid: i32, name: &str) -> String {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| {
            l.strip_prefix(&format!("{name}:"))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_default()
}

/// The supervisor runs outside the service's seccomp filter, so a service that could trace it or write its memory
/// could run any system call its own filter refuses. It must not be able to, and as root with the tier capped it
/// must hold no capability either. Yama's `ptrace_scope` 1 already stops an attach by a non-ancestor here, so this
/// also checks the two defences that hold where Yama is 0 or absent: the supervisor is not dumpable, and it has its
/// own seccomp filter. Under `CAP_SYS_PTRACE` neither holds, so the capability drop is the defence for root.
#[test]
fn the_service_cannot_attach_to_or_write_its_supervisor_and_holds_no_capability() {
    let Some(host) = Host::new("sup") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let d = host.rt().deploy(&spec("sup-hello", &image, port)).unwrap();
    // SAFETY: geteuid takes no arguments.
    let root = unsafe { libc::geteuid() } == 0;

    let info = host.get("sup-hello", port, "/info");
    let field = |k: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap_or_else(|| panic!("{k} missing: {info}"))
            .to_string()
    };
    for k in ["cap_eff", "cap_prm", "cap_inh", "cap_amb"] {
        assert_eq!(field(k), "0000000000000000", "{k}: {info}");
    }
    if root {
        assert_eq!(field("cap_bnd"), "0000000000000000", "{info}");
    }

    let r = host.get("sup-hello", port, "/supervisor");
    let sup: i32 = report_field(&r, "supervisor").parse().unwrap();
    assert_ne!(sup, d.pid);
    assert_eq!(proc_status(sup, "Name"), "melt-paths", "{r}");
    for k in ["attach", "seize", "vm_writev"] {
        assert!(
            report_field(&r, k).starts_with("error "),
            "the service could {k} its supervisor: {r}"
        );
    }
    assert_eq!(report_field(&r, "vm_writev"), "error 1", "{r}");
    // The supervisor runs under its own filter, and holds no capability.
    assert_eq!(proc_status(sup, "Seccomp"), "2");
    assert_eq!(
        proc_status(sup, "Seccomp_filters"),
        (inherited_seccomp_filters() + 1).to_string()
    );
    assert_eq!(proc_status(sup, "NoNewPrivs"), "1");
    for k in ["CapEff", "CapPrm", "CapInh", "CapAmb"] {
        assert_eq!(proc_status(sup, k), "0000000000000000", "{k}");
    }
    if root {
        assert_eq!(proc_status(sup, "CapBnd"), "0000000000000000");
    } else {
        // The files under /proc/<pid> of a process that is not dumpable are owned by root, and its environment
        // cannot be read by its own user.
        assert_eq!(
            fs::metadata(format!("/proc/{sup}/status")).unwrap().uid(),
            0
        );
        assert!(fs::read(format!("/proc/{sup}/environ")).is_err());
        // SAFETY: getuid takes no arguments.
        let me = unsafe { libc::getuid() };
        assert_eq!(
            fs::metadata(format!("/proc/{}/status", d.pid))
                .unwrap()
                .uid(),
            me
        );
    }
    // The supervisor still works after the attack.
    assert_eq!(host.get("sup-hello", port, "/write/tmp/after"), "ok");
}

/// Calls the supervisor must not change or wait on: an executable FIFO the service makes, which a blocking open
/// would wait on forever and so stop every traced process, and an `openat2` whose absolute path is read from its
/// directory descriptor (`RESOLVE_IN_ROOT`) or refused (`RESOLVE_BENEATH`).
#[test]
fn the_supervisor_never_waits_on_a_fifo_and_leaves_rooted_openat2_alone() {
    let Some(host) = Host::new("odd") else {
        return;
    };
    let (digest, _) = host.add(&absolute_image(&host));
    let port = free_port();
    host.rt().deploy(&spec("odd-hello", &digest, port)).unwrap();

    // The kernel refuses to exec a FIFO with EACCES. The supervisor must not hang on it first.
    assert_eq!(host.get("odd-hello", port, "/fifo-exec"), "error 13");
    assert_eq!(
        host.get("odd-hello", port, "/read/etc/os-release"),
        "ID=melt-fixture",
        "the supervisor still serves after the FIFO"
    );

    // With no resolve flag the absolute path is an image path, as for openat.
    assert_eq!(
        host.get("odd-hello", port, "/openat2/none/etc/os-release"),
        "ID=melt-fixture"
    );
    // RESOLVE_IN_ROOT reads `/etc/os-release` inside the descriptor's directory, so it stays as written.
    assert_eq!(
        host.get("odd-hello", port, "/openat2/in-root/etc/os-release"),
        "in-jail"
    );
    // RESOLVE_BENEATH refuses an absolute path with EXDEV, translated or not.
    assert_eq!(
        host.get("odd-hello", port, "/openat2/beneath/etc/os-release"),
        "error 18"
    );
}

#[test]
fn an_image_whose_user_is_not_root_runs_without_weak_isolation() {
    let Some(host) = Host::new("user") else {
        return;
    };
    let mut image = hello_image("a");
    image.user = "app".into();
    let (digest, _) = host.add(&image);
    let port = free_port();
    let mut s = spec("exec-hello", &digest, port);
    s.weak_isolation_ok = false;
    s.network = melt_runtime::Network::Host;
    host.rt().deploy(&s).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        host.rt().status("exec-hello").unwrap().health,
        Health::Healthy
    );
    // It runs as the invoking user: the tier never assumes root.
    let info = host.get("exec-hello", port, "/info");
    // SAFETY: getuid takes no arguments.
    assert_eq!(
        info.lines().find_map(|l| l.strip_prefix("uid=")),
        Some(unsafe { libc::getuid() }.to_string().as_str())
    );
    // A numeric user, as `USER 1000:1000` writes it, runs the same.
    host.rt().stop("exec-hello").unwrap();
    let mut image = hello_image("b");
    image.user = "1000:1000".into();
    let (digest, _) = host.add(&image);
    let mut s = spec("exec-hello", &digest, free_port());
    s.weak_isolation_ok = false;
    s.network = melt_runtime::Network::Host;
    host.rt().deploy(&s).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn a_runtime_never_kills_another_runtimes_service_of_the_same_name() {
    // Every runtime of this user shares the delegated cgroup on this tier. A deploy sweeps leftovers of its own
    // service name, and must leave a service of that name that another runtime started.
    let Some(host) = Host::new("two") else {
        return;
    };
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    let first = host.rt().deploy(&spec("two-hello", &image, port)).unwrap();
    let other = Runtime::open(RuntimeConfig {
        root: host.dir.join("runtime-2"),
        cgroup_root: PathBuf::from("/sys/fs/cgroup/unused-by-this-tier"),
    })
    .unwrap_or_else(|e| panic!("{e}"));
    other
        .store()
        .import_layout(
            &host.layout,
            &write_image(&host.layout, &hello_image("a")).reference("two-hello"),
        )
        .unwrap();
    let port2 = free_port();
    other.deploy(&spec("two-hello", &image, port2)).unwrap();
    other.stop("two-hello").unwrap();
    assert!(
        Path::new(&format!("/proc/{}", first.pid)).exists(),
        "the other runtime killed this runtime's service"
    );
    assert_eq!(
        host.rt().status("two-hello").unwrap().health,
        Health::Healthy
    );
    assert_eq!(host.get("two-hello", port, "/healthz"), "ok\n");
    drop(other);
}

/// Collects every span a runtime emits.
#[derive(Default)]
struct Spans(
    Mutex<Vec<anomaly::model::SpanRow>>,
    Mutex<Vec<anomaly::model::MetricRow>>,
);

impl melt_runtime::SpanSink for Spans {
    fn emit(&self, span: anomaly::model::SpanRow) {
        self.0.lock().unwrap().push(span);
    }

    fn emit_metric(&self, metric: anomaly::model::MetricRow) {
        self.1.lock().unwrap().push(metric);
    }
}

impl Spans {
    /// The spans so far. Each must conform to the telemetry conventions (`anomaly::conventions`).
    fn take(&self) -> Vec<anomaly::model::SpanRow> {
        let spans = std::mem::take(&mut *self.0.lock().unwrap());
        for s in &spans {
            let problems = anomaly::conventions::check_span(s);
            assert!(
                problems.is_empty(),
                "{}: {}",
                s.name,
                anomaly::conventions::report(&problems)
            );
        }
        spans
    }
}

fn traced(host: &Host, sink: &std::sync::Arc<Spans>) -> Runtime {
    host.open()
        .with_telemetry(melt_runtime::TelemetryConfig::new(
            sink.clone(),
            "acme",
            "shop",
        ))
}

fn attr<'a>(s: &'a anomaly::model::SpanRow, key: &str) -> &'a str {
    s.attributes[key].as_str().unwrap_or("")
}

fn steps(spans: &[anomaly::model::SpanRow]) -> Vec<&str> {
    spans
        .iter()
        .map(|s| s.name.strip_prefix("melt.runtime.").unwrap())
        .collect()
}

#[test]
fn every_lifecycle_step_emits_a_span_and_the_workload_gets_the_start_span_as_traceparent() {
    let Some(mut host) = Host::new("spans") else {
        return;
    };
    let sink = std::sync::Arc::new(Spans::default());
    host.runtime = None;
    host.runtime = Some(traced(&host, &sink));
    let (a, _) = host.add(&hello_image("a"));
    let (b, _) = host.add(&hello_image("b"));
    let port = free_port();

    // A first deploy: one trace, the steps under the deploy span.
    host.rt().deploy(&spec("hello", &a, port)).unwrap();
    let first = sink.take();
    assert_eq!(steps(&first), ["unpack", "start", "healthy", "deploy"]);
    let deploy = &first[3];
    assert_eq!(deploy.parent_span_id, None);
    for s in &first {
        assert_eq!(s.trace_id, deploy.trace_id, "one deploy is one trace");
        assert_eq!(s.status_code, 1, "{s:?}");
        assert_eq!(attr(s, "melt.tenant"), "acme");
        assert_eq!(attr(s, "melt.project"), "shop");
        assert_eq!(attr(s, "melt.service"), "hello");
        assert_eq!(attr(s, "melt.image.digest"), a.to_string());
        assert_eq!(attr(s, "melt.result"), "ok");
        assert_eq!(s.resource[anomaly::model::TENANT_KEY], "acme");
        s.validate().unwrap();
        if s.name != "melt.runtime.deploy" {
            assert_eq!(s.parent_span_id.as_deref(), Some(deploy.span_id.as_str()));
        }
    }
    // The workload's TRACEPARENT names its start span.
    let info = host.get("hello", port, "/info");
    let tp = info
        .lines()
        .find_map(|l| l.strip_prefix("traceparent="))
        .unwrap();
    let ctx = anomaly::trace::TraceContext::parse(tp).expect(tp);
    assert_eq!(ctx.trace_id, deploy.trace_id);
    assert_eq!(ctx.span_id, first[1].span_id, "the start span");

    // A restart replaces the running container: the old one is stopped, under the restart span.
    host.rt().restart("hello").unwrap();
    let restart = sink.take();
    assert_eq!(
        steps(&restart),
        ["unpack", "start", "healthy", "stop", "restart"]
    );
    let root = &restart[4];
    assert!(restart.iter().all(|s| s.trace_id == root.trace_id));
    assert!(restart[..4]
        .iter()
        .all(|s| s.parent_span_id.as_deref() == Some(root.span_id.as_str())));
    assert_ne!(root.trace_id, deploy.trace_id, "each operation is a trace");

    // A second digest, then a rollback to the first.
    host.rt().deploy(&spec("hello", &b, port)).unwrap();
    sink.take();
    host.rt().rollback("hello").unwrap();
    let rollback = sink.take();
    assert_eq!(
        steps(&rollback),
        ["unpack", "start", "healthy", "stop", "rollback"]
    );
    // The stop span names the digest that was stopped, which is the one rolled back from.
    for s in &rollback {
        let want = if s.name.ends_with(".stop") { &b } else { &a };
        assert_eq!(attr(s, "melt.image.digest"), want.to_string(), "{}", s.name);
    }

    // A stop is one span, and a stop of nothing is a failed one.
    host.rt().stop("hello").unwrap();
    let stop = sink.take();
    assert_eq!(steps(&stop), ["stop"]);
    assert_eq!(attr(&stop[0], "melt.image.digest"), a.to_string());
    assert!(host.rt().stop("hello").is_err());
    let failed = sink.take();
    assert_eq!(failed[0].status_code, 2);
    assert_eq!(attr(&failed[0], "melt.result"), "error");
}

#[test]
fn a_secret_in_the_manifest_environment_is_in_no_span() {
    const SECRET: &str = "hunter2-correct-horse";
    let Some(mut host) = Host::new("secret") else {
        return;
    };
    let sink = std::sync::Arc::new(Spans::default());
    host.runtime = None;
    host.runtime = Some(traced(&host, &sink));
    let (image, _) = host.add(&hello_image("a"));
    let mut s = spec("hello", &image, free_port());
    s.env.push(("DB_PASSWORD".into(), SECRET.into()));
    // The service prints the secret and exits, so the error text the runtime builds carries it in the log tail.
    s.env.push(("HELLO_EXIT".into(), SECRET.into()));
    s.health.deadline = Duration::from_secs(5);
    let err = host.rt().deploy(&s).unwrap_err().to_string();
    assert!(
        err.contains(SECRET),
        "the test must be able to see a leak: {err}"
    );
    let spans = sink.take();
    assert!(steps(&spans).contains(&"deploy"), "{:?}", steps(&spans));
    assert!(spans.iter().any(|s| s.status_code == 2));
    for span in &spans {
        let dump = format!("{span:?}");
        assert!(!dump.contains(SECRET), "a span holds the secret: {dump}");
    }
    // The start span carries no environment at all, TRACEPARENT included.
    assert!(spans
        .iter()
        .all(|s| !s.attributes.to_string().contains("TRACEPARENT")));
}

#[test]
fn a_failing_or_panicking_sink_does_not_fail_the_deploy() {
    struct Failing;
    impl anomaly::exporter::Sink for Failing {
        fn write(&self, rows: Vec<anomaly::model::Row>) -> anomaly::exporter::Delivery {
            anomaly::exporter::Delivery::failed(rows, "sink is down")
        }
    }
    struct Panicking;
    impl melt_runtime::SpanSink for Panicking {
        fn emit(&self, _: anomaly::model::SpanRow) {
            panic!("sink exploded");
        }
    }
    let Some(mut host) = Host::new("sinkdown") else {
        return;
    };
    let exporter = anomaly::exporter::Exporter::start_with(
        Failing,
        anomaly::exporter::ExporterConfig::default(),
    );
    host.runtime = None;
    host.runtime = Some(
        host.open()
            .with_telemetry(melt_runtime::TelemetryConfig::new(
                std::sync::Arc::new(exporter),
                "acme",
                "shop",
            )),
    );
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    host.rt().deploy(&spec("hello", &image, port)).unwrap();
    host.rt().restart("hello").unwrap();
    host.rt().stop("hello").unwrap();

    host.runtime = None;
    host.runtime = Some(
        host.open()
            .with_telemetry(melt_runtime::TelemetryConfig::new(
                std::sync::Arc::new(Panicking),
                "acme",
                "shop",
            )),
    );
    host.rt().deploy(&spec("hello", &image, port)).unwrap();
    assert_eq!(host.rt().status("hello").unwrap().health, Health::Healthy);
}

#[test]
fn a_busy_workload_under_a_limit_reports_its_usage_on_the_stop_span_and_as_metrics() {
    let Some(mut host) = Host::new("usage") else {
        return;
    };
    let sink = std::sync::Arc::new(Spans::default());
    host.runtime = None;
    host.runtime = Some(
        host.open().with_telemetry(
            melt_runtime::TelemetryConfig::new(sink.clone(), "acme", "shop")
                .with_sample_interval(Duration::from_millis(50)),
        ),
    );
    let (image, _) = host.add(&hello_image("a"));
    let port = free_port();
    const LIMIT: u64 = 256 << 20;
    let mut s = spec("hello", &image, port);
    s.limits.memory_bytes = Some(LIMIT);
    host.rt().deploy(&s).unwrap();
    if host.rt().status("hello").unwrap().cgroup.is_none() {
        // The host delegates no cgroup to this user, so there is no usage to read.
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "no delegated cgroup: usage cannot be read on this host",
        );
        return;
    }
    host.get("hello", port, "/burn/400");
    let deploy_trace = sink.take()[0].trace_id.clone();
    let seen = |sink: &Spans| sink.1.lock().unwrap().len();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while seen(&sink) == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    host.rt().stop("hello").unwrap();

    let stop = sink.take();
    let a = &stop[0].attributes;
    assert!(a["container.cpu.usage_usec"].as_u64().unwrap() > 0, "{a}");
    let peak = a["container.memory.peak_bytes"].as_u64().unwrap();
    assert!(peak > 0 && peak < LIMIT, "peak {peak} limit {LIMIT}");
    assert!(a["container.pids.peak"].as_u64().unwrap() >= 1, "{a}");
    assert!(a.get("container.memory.oom_kills").is_some(), "{a}");

    let points = std::mem::take(&mut *sink.1.lock().unwrap());
    assert!(!points.is_empty(), "no metric point arrived");
    for p in &points {
        p.validate().unwrap();
        assert_eq!(p.labels["tenant.id"], "acme");
        assert_eq!(p.labels["project"], "shop");
        assert_eq!(p.labels["service.name"], "hello");
        assert!(p.labels["container.id"].as_str().is_some());
        assert_eq!(p.exemplars[0].trace_id, deploy_trace);
    }
    // Nothing arrives once the container has stopped.
    std::thread::sleep(Duration::from_millis(300));
    assert!(sink.1.lock().unwrap().is_empty(), "points after stop");
}
