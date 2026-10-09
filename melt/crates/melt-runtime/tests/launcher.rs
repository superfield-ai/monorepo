//! The launcher, end to end. These tests need root with CAP_SYS_ADMIN, cgroup v2, and overlayfs, so they run in
//! the privileged CI image the way forgectl CI runs. As an ordinary user each one fails with a message that says how
//! to run it. None of them skips.
//!
//! Each test builds its images in the test from the static hello-service binary, computes their digests, imports
//! them, and launches them on a runtime rooted in its own tmpfs and its own cgroup.

mod support;

use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

use melt_runtime::{
    Digest, Error, Exit, Health, HealthCheck, ImageRef, Limits, Runtime, RuntimeConfig, ServiceSpec,
};
use support::*;

struct Host {
    runtime: Option<Runtime>,
    layout: TempDir,
    _cgroup: TestCgroup,
    _fs: Tmpfs,
}

impl Host {
    fn new(tag: &str) -> Host {
        require_root();
        let fs = Tmpfs::new(tag);
        let cgroup = TestCgroup::new(tag);
        let runtime = Runtime::open(RuntimeConfig {
            root: fs.0.join("runtime"),
            cgroup_root: cgroup.0.clone(),
        })
        .unwrap_or_else(|e| panic!("{e}"));
        Host {
            runtime: Some(runtime),
            layout: TempDir::new(&format!("{tag}-layout")),
            _cgroup: cgroup,
            _fs: fs,
        }
    }

    fn rt(&self) -> &Runtime {
        self.runtime.as_ref().unwrap()
    }

    /// Write `image` into this host's layout and import it by digest.
    fn add(&self, image: &Image) -> Digest {
        let built = write_image(self.layout.path(), image);
        self.rt()
            .store()
            .import_layout(self.layout.path(), &built.reference("hello"))
            .unwrap()
    }

    fn info(&self, name: &str) -> HashMap<String, String> {
        let (status, body) = self
            .rt()
            .with_container(name, |c| c.http_get(8080, "/info", Duration::from_secs(5)))
            .unwrap()
            .unwrap();
        assert_eq!(status, 200, "{body}");
        body.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn get(&self, name: &str, path: &str) -> String {
        let (status, body) = self
            .rt()
            .with_container(name, |c| c.http_get(8080, path, Duration::from_secs(5)))
            .unwrap()
            .unwrap();
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    fn exists(&self, name: &str, path: &str) -> bool {
        let (_, body) = self
            .rt()
            .with_container(name, |c| {
                c.http_get(8080, &format!("/exists{path}"), Duration::from_secs(5))
            })
            .unwrap()
            .unwrap();
        body == "yes"
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Stop every container before the cgroup and the tmpfs go.
        drop(self.runtime.take());
    }
}

fn spec(name: &str, image: &Digest) -> ServiceSpec {
    let mut s = ServiceSpec::new(name, image.clone(), HealthCheck::http(8080, "/healthz"));
    s.stop_grace = Duration::from_secs(5);
    s
}

fn ns(pid: &str, kind: &str) -> String {
    fs::read_link(format!("/proc/{pid}/ns/{kind}"))
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn a_service_runs_isolated_limited_and_read_only() {
    let host = Host::new("isolated");
    let image = host.add(&hello_image("a"));
    let mut s = spec("hello", &image);
    s.limits = Limits {
        memory_bytes: Some(64 << 20),
        pids: Some(32),
        cpu_millis: Some(250),
    };
    let deployed = host.rt().deploy(&s).unwrap();
    assert_eq!(deployed.digest, image);
    assert_eq!(deployed.previous, None);

    // Namespaces, seen from the host.
    let pid = deployed.pid.to_string();
    for kind in ["pid", "mnt", "uts", "ipc", "net", "cgroup"] {
        assert_ne!(
            ns(&pid, kind),
            ns("self", kind),
            "the container shares the host's {kind} namespace"
        );
    }

    // cgroup limits, seen from the host.
    let status = host.rt().status("hello").unwrap();
    assert_eq!(status.health, Health::Healthy);
    assert_eq!(status.current.as_ref(), Some(&image));
    let cg = status.cgroup.unwrap();
    let read = |f: &str| fs::read_to_string(cg.join(f)).unwrap().trim().to_string();
    assert_eq!(read("memory.max"), (64u64 << 20).to_string());
    assert_eq!(read("pids.max"), "32");
    assert_eq!(read("cpu.max"), "25000 100000");
    assert!(
        read("cgroup.procs").lines().any(|l| l == pid),
        "PID 1 of the container is in its cgroup"
    );

    // The same, seen from inside.
    let info = host.info("hello");
    assert_eq!(info["version"], "a");
    assert_eq!(
        info["pid"], "1",
        "the service is PID 1 of its own PID namespace"
    );
    assert_eq!(info["hostname"], "hello");
    assert_eq!(info["uid"], "0");
    assert_eq!(info["memory_max"], (64u64 << 20).to_string());
    assert_eq!(info["pids_max"], "32");
    assert_eq!(info["cgroup"], "0::/", "its own cgroup is the root it sees");
    assert_eq!(
        info["root_write"],
        format!("error {}", libc::EROFS),
        "/ is read-only"
    );
    assert_eq!(info["tmp_write"], "ok", "/tmp is writable");
    assert_eq!(
        info["cap_eff"], "00000000a80425fb",
        "the default capability set only"
    );
    assert_eq!(info["cap_bnd"], "00000000a80425fb");
    assert_eq!(info["no_new_privs"], "1");

    // The overlay applied the second layer's whiteouts.
    assert!(host.exists("hello", "/etc/kept.txt"));
    assert!(
        !host.exists("hello", "/etc/gone.txt"),
        "a .wh. file hides a lower file"
    );
    assert!(
        !host.exists("hello", "/data/old"),
        "an opaque directory hides lower entries"
    );
    assert!(host.exists("hello", "/data/new"));

    // A clean stop: SIGTERM, exit 0, the cgroup removed.
    let exit = host.rt().stop("hello").unwrap();
    assert_eq!(exit, Exit::Code(0), "the service exits 0 on SIGTERM");
    assert!(!cg.exists(), "the container's cgroup is removed");
    assert_eq!(host.rt().status("hello").unwrap().health, Health::Stopped);
}

#[test]
fn a_new_digest_replaces_the_old_and_rolls_back() {
    let host = Host::new("replace");
    let a = host.add(&hello_image("a"));
    let b = host.add(&hello_image("b"));
    assert_ne!(a, b);
    let first = host.rt().deploy(&spec("svc", &a)).unwrap();
    assert_eq!(host.info("svc")["version"], "a");
    let first_cgroup = host.rt().status("svc").unwrap().cgroup.unwrap();

    let second = host.rt().deploy(&spec("svc", &b)).unwrap();
    assert_eq!(second.previous.as_ref(), Some(&a));
    assert_ne!(second.container_id, first.container_id);
    assert_eq!(host.info("svc")["version"], "b");
    assert!(
        !first_cgroup.exists(),
        "the replaced container is stopped and removed"
    );
    let status = host.rt().status("svc").unwrap();
    assert_eq!(
        (status.current, status.previous),
        (Some(b.clone()), Some(a.clone()))
    );

    // An image no service uses goes. Both of this service's images stay, so rollback needs no network.
    let unused = host.add(&{
        let mut i = hello_image("unused");
        i.layers.push(vec![file("unused.txt", b"u", 0o644)]);
        i
    });
    let report = host.rt().gc().unwrap();
    assert!(report.blobs_removed >= 3, "{report:?}");
    assert!(!host.rt().store().has_blob(&unused));
    assert!(host.rt().store().has_blob(&a));
    assert!(host.rt().store().has_blob(&b));

    let back = host.rt().rollback("svc").unwrap();
    assert_eq!(back.digest, a);
    assert_eq!(back.previous.as_ref(), Some(&b));
    assert_eq!(host.info("svc")["version"], "a");

    let again = host.rt().rollback("svc").unwrap();
    assert_eq!(
        again.digest, b,
        "rolling back twice returns to where you started"
    );
    assert_eq!(host.info("svc")["version"], "b");
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn an_unhealthy_digest_leaves_the_old_one_serving() {
    let host = Host::new("unhealthy");
    let good = host.add(&hello_image("good"));
    let bad = host.add(&{
        let mut i = hello_image("bad");
        i.env.push("HELLO_HEALTHY=0".into());
        i
    });
    let first = host.rt().deploy(&spec("svc", &good)).unwrap();
    let mut s = spec("svc", &bad);
    s.health.deadline = Duration::from_secs(2);
    match host.rt().deploy(&s) {
        Err(Error::Unhealthy(m)) => assert!(m.contains("503"), "{m}"),
        other => panic!("expected unhealthy, got {other:?}"),
    }
    let status = host.rt().status("svc").unwrap();
    assert_eq!(status.health, Health::Healthy);
    assert_eq!(status.current.as_ref(), Some(&good));
    assert_eq!(status.previous, None, "a refused digest is never recorded");
    assert_eq!(
        status.container_id.as_deref(),
        Some(first.container_id.as_str())
    );
    assert_eq!(host.info("svc")["version"], "good");
    let leftover: Vec<_> = fs::read_dir(&host._cgroup.0)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .collect();
    assert_eq!(leftover.len(), 1, "only the serving container has a cgroup");
}

#[test]
fn a_tampered_layer_in_the_store_is_refused_at_launch() {
    let host = Host::new("tamper");
    let built = write_image(host.layout.path(), &hello_image("a"));
    host.rt()
        .store()
        .import_layout(host.layout.path(), &built.reference("hello"))
        .unwrap();
    flip_byte(&host.rt().store().blob_path(&built.layers[1]));
    match host.rt().deploy(&spec("svc", &built.digest)) {
        Err(Error::DigestMismatch { expected, .. }) => assert_eq!(expected, built.layers[1]),
        other => panic!("expected a digest mismatch, got {other:?}"),
    }
    assert!(
        !host
            .rt()
            .root()
            .join("images/layers")
            .join(built.layers[1].hex())
            .exists(),
        "nothing is unpacked from a tampered layer"
    );
    assert_eq!(
        fs::read_dir(&host._cgroup.0)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count(),
        0
    );
}

#[test]
fn a_non_root_image_user_has_no_capabilities() {
    let host = Host::new("user");
    let image = host.add(&{
        let mut i = hello_image("u");
        i.user = "1000:1000".into();
        i
    });
    host.rt().deploy(&spec("svc", &image)).unwrap();
    let info = host.info("svc");
    assert_eq!(info["uid"], "1000");
    assert_eq!(info["cap_eff"], "0000000000000000");
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_failed_exec_names_its_step() {
    let host = Host::new("exec");
    let image = host.add(&{
        let mut i = hello_image("x");
        i.entrypoint = vec!["/bin/missing".into()];
        i
    });
    match host.rt().deploy(&spec("svc", &image)) {
        Err(Error::Launch { step, errno }) => {
            assert_eq!(step, "execve the entrypoint");
            assert_eq!(errno, libc::ENOENT);
        }
        other => panic!("expected a launch error, got {other:?}"),
    }
    assert_eq!(
        fs::read_dir(&host._cgroup.0)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count(),
        0
    );
    assert_eq!(
        fs::read_dir(host.rt().root().join("containers"))
            .unwrap()
            .count(),
        0
    );
}

/// An image whose own `/etc/passwd` and `/etc/group` define `app`.
fn image_with_users(version: &str, user: &str) -> Image {
    let mut i = hello_image(version);
    i.layers.push(vec![
        Entry::Dir("etc"),
        file(
            "etc/passwd",
            b"root:x:0:0:root:/root:/bin/sh\napp:x:1000:1001:App:/home/app:/bin/sh\n",
            0o644,
        ),
        file(
            "etc/group",
            b"root:x:0:\nappgrp:x:1001:\nstaff:x:50:app\n",
            0o644,
        ),
    ]);
    i.user = user.into();
    i
}

#[test]
fn the_default_seccomp_filter_refuses_dangerous_calls() {
    let host = Host::new("seccomp");
    let image = host.add(&hello_image("s"));
    host.rt().deploy(&spec("svc", &image)).unwrap();
    // get_mempolicy needs no privilege from the kernel. Only the filter refuses it.
    assert_eq!(
        host.get("svc", "/syscall/get_mempolicy"),
        format!("errno {}", libc::EPERM)
    );
    let info = host.info("svc");
    assert_eq!(info["seccomp"], "2", "PID 1 runs in seccomp filter mode");
    assert_eq!(
        info["seccomp_filters"], "2",
        "the allow list and the clone3 program"
    );
    // clone3 answers ENOSYS, so glibc falls back to clone, which the filter allows without namespace flags.
    assert_eq!(host.get("svc", "/thread"), "ok", "threads still start");
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn containers_get_their_own_dev_pts() {
    let host = Host::new("pts");
    let image = host.add(&hello_image("p"));
    host.rt().deploy(&spec("svc", &image)).unwrap();
    let pty = host.get("svc", "/pty");
    assert!(pty.starts_with("ok /dev/pts/"), "{pty}");
    assert_eq!(
        pty, "ok /dev/pts/0",
        "a new devpts instance numbers from zero"
    );
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn named_users_resolve_from_the_image_files() {
    let host = Host::new("named");
    let by_name = host.add(&image_with_users("n", "app"));
    host.rt().deploy(&spec("svc", &by_name)).unwrap();
    let info = host.info("svc");
    assert_eq!(info["uid"], "1000");
    assert_eq!(info["gid"], "1001", "the passwd entry's group");
    assert_eq!(info["groups"], "50", "supplementary groups from /etc/group");
    assert_eq!(info["home"], "/home/app");
    assert_eq!(info["cap_eff"], "0000000000000000");

    let with_group = host.add(&image_with_users("g", "app:staff"));
    host.rt().deploy(&spec("svc", &with_group)).unwrap();
    assert_eq!(host.info("svc")["gid"], "50");
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_user_the_image_does_not_define_is_refused_by_step() {
    let host = Host::new("ghost");
    let ghost = host.add(&image_with_users("x", "ghost"));
    // A layer above that whites out /etc/passwd hides the lower file, so `app` is gone too.
    let hidden = host.add(&{
        let mut i = image_with_users("y", "app");
        i.layers
            .push(vec![Entry::Dir("etc"), Entry::Whiteout("etc/passwd")]);
        i
    });
    for image in [ghost, hidden] {
        match host.rt().deploy(&spec("svc", &image)) {
            Err(Error::Refused { step, reason }) => {
                assert_eq!(step, "resolve the image user");
                assert!(reason.contains("/etc/passwd"), "{reason}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
    assert_eq!(
        fs::read_dir(&host._cgroup.0)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count(),
        0
    );
    assert_eq!(
        fs::read_dir(host.rt().root().join("containers"))
            .unwrap()
            .count(),
        0
    );
}

/// The plan's M1 exit: an image built by another OCI tool runs. `docker save` writes an OCI image layout. Docker is
/// used here only as that tool. The launcher never calls it. CI primes `postgres:16` (ci/prime-test-images.sh).
#[test]
fn an_image_saved_by_another_oci_tool_runs() {
    let host = Host::new("docker");
    let tarball = host.layout.path().join("postgres.tar");
    let saved = Command::new("docker")
        .args(["save", "-o"])
        .arg(&tarball)
        .arg(melt_runtime::testpg::IMAGE)
        .status();
    assert!(
        matches!(saved, Ok(s) if s.success()),
        "this test needs docker with {} loaded, as CI has after ci/prime-test-images.sh; it cannot be skipped",
        melt_runtime::testpg::IMAGE
    );
    let layout = host.layout.path().join("postgres");
    tar::Archive::new(fs::File::open(&tarball).unwrap())
        .unpack(&layout)
        .unwrap();
    let index: serde_json::Value =
        serde_json::from_slice(&fs::read(layout.join("index.json")).unwrap()).unwrap();
    let digest = index["manifests"][0]["digest"].as_str().unwrap();
    let reference = ImageRef::parse(&format!("postgres@{digest}")).unwrap();
    let digest = host
        .rt()
        .store()
        .import_layout(&layout, &reference)
        .unwrap();

    let mut s = spec("pg-version", &digest);
    s.args = Some(vec!["postgres".into(), "--version".into()]);
    let c = host.rt().run(&s).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while c.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "postgres --version did not finish"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = c.log_tail(4096);
    assert_eq!(c.stop(Duration::ZERO).unwrap(), Exit::Code(0), "{log}");
    assert!(log.contains("PostgreSQL) 16"), "{log}");
}
