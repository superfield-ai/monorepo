//! The root launcher tier, end to end. Root is only an explicit opt-in (docs/engineering-strategy.md, "No Superfield
//! tooling needs root"), and these tests cover that opt-in tier. They need root with CAP_SYS_ADMIN, cgroup v2, and
//! overlayfs. The CI job never runs as root, so ci/not-run-in-ci.tsv names each one, and they run as root on a host
//! that opts in. As an ordinary user each one fails with a message that says how to run it. None of them skips. The
//! unprivileged tier, which CI runs, has its own tests in tests/unprivileged.rs.
//!
//! Each test builds its images in the test from the static hello-service binary, computes their digests, imports
//! them, and launches them on a runtime rooted in its own tmpfs and its own cgroup.

mod support;

use std::collections::HashMap;
use std::fs;
use std::time::Duration;

use melt_runtime::{
    Digest, Error, Exit, Health, HealthCheck, Limits, Mount, Runtime, RuntimeConfig, ServiceSpec,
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

/// `GET path` against 127.0.0.1:`port` on the host. Returns the status line and the body.
fn host_get(port: u16, path: &str) -> std::io::Result<(String, String)> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
    )?;
    let mut text = String::new();
    s.read_to_string(&mut text)?;
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    Ok((
        head.lines().next().unwrap_or("").to_string(),
        body.to_string(),
    ))
}

/// The listening sockets of the host's network namespace, as `address:port` in hex with the state, from /proc.
fn host_listeners() -> Vec<String> {
    fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(3) == Some(&"0A")).then(|| f[1].to_string())
        })
        .collect()
}

/// The inodes of the sockets listening on `port`, from /proc/net/tcp. An inode names one socket for its whole life,
/// so it tells our listener from whatever another process binds to the same port number afterwards.
fn listener_inodes(port: u16) -> Vec<String> {
    let suffix = format!(":{port:04X}");
    fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(3) == Some(&"0A") && f.get(1).is_some_and(|a| a.ends_with(&suffix)))
                .then(|| f[9].to_string())
        })
        .collect()
}

#[test]
fn a_published_port_reaches_the_service_on_loopback_only() {
    let host = Host::new("publish");
    let image = host.add(&hello_image("pub"));
    host.rt().deploy(&spec("svc", &image)).unwrap();
    let published = host
        .rt()
        .with_container("svc", |c| c.publish_loopback(8080))
        .unwrap()
        .unwrap();
    let port = published.port();
    assert!(port > 1024);

    // The service answers through the host's port, and the port is not the service's own.
    let (status, body) = host_get(port, "/healthz").unwrap();
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, "ok\n");
    // The listener is on 127.0.0.1 and on nothing wider.
    let want = format!("0100007F:{port:04X}");
    let all = host_listeners();
    assert!(all.contains(&want), "{want} not in {all:?}");
    assert!(
        !all.iter()
            .any(|a| a.ends_with(&format!(":{port:04X}")) && a != &want),
        "the port is also open on another address: {all:?}"
    );

    // Several connections at once.
    let threads: Vec<_> = (0..8)
        .map(|_| std::thread::spawn(move || host_get(port, "/healthz").unwrap().1))
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), "ok\n");
    }

    // Dropping the handle closes the host port. The container keeps serving. A later connect to the port number
    // proves nothing, because another process on a busy host may bind the same number the moment it is free. So
    // the check is that the listening socket itself is gone, by its inode.
    let ours = listener_inodes(port);
    assert!(
        !ours.is_empty(),
        "the published port has a listening socket"
    );
    drop(published);
    let after = listener_inodes(port);
    assert!(
        ours.iter().all(|i| !after.contains(i)),
        "the listening socket {ours:?} is still open after the handle dropped: {after:?}"
    );
    assert_eq!(host.get("svc", "/healthz"), "ok\n");
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_port_nothing_listens_on_closes_the_connection() {
    let host = Host::new("publish-dead");
    let image = host.add(&hello_image("dead"));
    host.rt().deploy(&spec("svc", &image)).unwrap();
    let published = host
        .rt()
        .with_container("svc", |c| c.publish_loopback(9))
        .unwrap()
        .unwrap();
    // The host side accepts. The upstream connect fails, so the client sees the end of the stream and no data.
    assert!(host_get(published.port(), "/healthz").map_or(true, |(_, body)| body.is_empty()));
    drop(published);
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_user_set_on_the_spec_replaces_the_image_user() {
    let host = Host::new("spec-user");
    // The image runs as root. The spec asks for `app`.
    let image = host.add(&image_with_users("su", ""));
    host.rt().deploy(&spec("svc", &image)).unwrap();
    assert_eq!(host.info("svc")["uid"], "0");
    let mut as_app = spec("svc", &image);
    as_app.user = Some("app".into());
    host.rt().deploy(&as_app).unwrap();
    let info = host.info("svc");
    assert_eq!(info["uid"], "1000");
    assert_eq!(info["gid"], "1001");
    assert_eq!(info["groups"], "50");
    // The state file keeps it, so a restart runs as `app` again.
    host.rt().restart("svc").unwrap();
    assert_eq!(host.info("svc")["uid"], "1000");
    // A name the image does not define is refused at the named step.
    let mut nobody = spec("other", &image);
    nobody.user = Some("ghost".into());
    match host.rt().deploy(&nobody) {
        Err(Error::Refused { step, .. }) => assert_eq!(step, "resolve the image user"),
        other => panic!("expected the user to be refused, got {other:?}"),
    }
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn files_are_put_into_and_read_from_a_running_container() {
    use std::os::unix::fs::MetadataExt;
    let host = Host::new("put-file");
    let image = host.add(&hello_image("pf"));
    host.rt().deploy(&spec("svc", &image)).unwrap();
    assert!(!host.exists("svc", "/tmp/put.txt"));
    host.rt()
        .with_container("svc", |c| {
            c.put_file("/tmp/put.txt", b"hello", 0o600, 1000, 1001)
                .unwrap();
            assert!(c.put_file("/tmp/put.txt", b"again", 0o600, 0, 0).is_err());
            assert!(c.put_file("/tmp/../etc/x", b"x", 0o600, 0, 0).is_err());
            assert!(c.put_file("relative", b"x", 0o600, 0, 0).is_err());
            assert_eq!(c.read_file("/tmp/put.txt").unwrap(), b"hello");
            let m = fs::metadata(format!("/proc/{}/root/tmp/put.txt", c.pid())).unwrap();
            assert_eq!((m.uid(), m.gid(), m.mode() & 0o777), (1000, 1001, 0o600));
        })
        .unwrap();
    assert!(host.exists("svc", "/tmp/put.txt"));
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_volume_is_read_write_and_a_secret_mount_is_read_only() {
    let host = Host::new("mounts");
    let src = TempDir::new("mounts-src");
    let volume = src.path().join("volume");
    let secrets = src.path().join("secrets");
    fs::create_dir_all(&volume).unwrap();
    fs::create_dir_all(&secrets).unwrap();
    fs::write(volume.join("old.txt"), "from the host").unwrap();
    fs::write(secrets.join("token"), "s3cret").unwrap();
    let image = host.add(&hello_image("mt"));
    let mut svc = spec("svc", &image);
    svc.mounts = vec![
        Mount {
            source: volume.clone(),
            target: "/data/vol".into(),
            read_only: false,
        },
        // /run is a tmpfs the launcher mounts, so this target's parents are made inside it.
        Mount {
            source: secrets.clone(),
            target: "/run/secrets".into(),
            read_only: true,
        },
    ];
    host.rt().deploy(&svc).unwrap();
    assert_eq!(host.get("svc", "/read/data/vol/old.txt"), "from the host");
    assert_eq!(host.get("svc", "/read/run/secrets/token"), "s3cret");
    // The volume takes a write, and the host sees it. The secret mount refuses one (EROFS is 30).
    assert_eq!(host.get("svc", "/write/data/vol/new.txt"), "ok");
    assert_eq!(fs::read_to_string(volume.join("new.txt")).unwrap(), "x");
    assert_eq!(host.get("svc", "/write/run/secrets/new"), "error 30");
    assert!(!secrets.join("new").exists());
    // The root stays read-only, and the mounts show in the state file as paths only.
    assert_eq!(host.info("svc")["root_write"], "error 30");
    let state = fs::read_to_string(host.rt().root().join("services/svc.json")).unwrap();
    assert!(state.contains("/run/secrets"), "{state}");
    assert!(!state.contains("s3cret"), "{state}");
    // A restart mounts them again from the recorded spec.
    host.rt().restart("svc").unwrap();
    assert_eq!(host.get("svc", "/read/run/secrets/token"), "s3cret");
    assert_eq!(host.get("svc", "/read/data/vol/new.txt"), "x");
    // The host sees the secret as plain files owned by whoever made them, and nothing leaks into the other mount.
    assert_eq!(host.get("svc", "/exists/data/vol/token"), "no");
    assert_eq!(host.rt().stop("svc").unwrap(), Exit::Code(0));
}

#[test]
fn a_link_in_the_image_cannot_send_a_mount_to_the_host() {
    let host = Host::new("mount-link");
    let src = TempDir::new("mount-link-src");
    let dir = src.path().join("dir");
    fs::create_dir_all(&dir).unwrap();
    // The image's `/evil` points at an absolute host-looking path. It must resolve inside the container.
    let escape = src.path().join("escape");
    fs::create_dir_all(&escape).unwrap();
    let target: &'static str = Box::leak(escape.to_string_lossy().into_owned().into_boxed_str());
    let mut image = hello_image("ml");
    image.layers[0].push(Entry::Symlink("evil", target));
    let image = host.add(&image);
    let mut svc = spec("svc", &image);
    svc.mounts = vec![Mount {
        source: dir.clone(),
        target: "/evil/inside".into(),
        read_only: true,
    }];
    // The target path lies behind a link that leaves the image. The launcher either mounts inside the container
    // or refuses. It never touches the host directory the link names.
    let _ = host.rt().deploy(&svc);
    assert_eq!(
        fs::read_dir(&escape).unwrap().count(),
        0,
        "the host directory the image's link names was written to"
    );
    let _ = host.rt().stop("svc");
}

#[test]
fn bad_mounts_are_refused_before_a_container_starts() {
    let host = Host::new("mount-bad");
    let src = TempDir::new("mount-bad-src");
    let dir = src.path().join("dir");
    fs::create_dir_all(&dir).unwrap();
    let file = src.path().join("file");
    fs::write(&file, "x").unwrap();
    let link = src.path().join("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let image = host.add(&hello_image("mb"));
    let mount = |source: &std::path::Path, target: &str| Mount {
        source: source.to_path_buf(),
        target: target.into(),
        read_only: true,
    };
    let cases = [
        (mount(&dir, "relative"), "not absolute"),
        (mount(&dir, "/a/../etc"), "`..`"),
        (mount(&dir, "/proc/x"), "system directory"),
        (mount(&dir, "/dev"), "system directory"),
        (mount(&file, "/data/f"), "not a directory"),
        (mount(&link, "/data/l"), "not a directory"),
        (
            mount(&src.path().join("missing"), "/data/m"),
            "cannot be read",
        ),
        (
            mount(std::path::Path::new("rel"), "/data/r"),
            "not absolute",
        ),
    ];
    for (m, why) in cases {
        let mut svc = spec("svc", &image);
        svc.mounts = vec![m.clone()];
        match host.rt().deploy(&svc) {
            Err(Error::Invalid(msg)) => assert!(msg.contains(why), "{m:?}: {msg}"),
            other => panic!("{m:?} should be refused ({why}), got {other:?}"),
        }
    }
    let mut twice = spec("svc", &image);
    twice.mounts = vec![mount(&dir, "/data/same"), mount(&dir, "/data/same")];
    assert!(matches!(host.rt().deploy(&twice), Err(Error::Invalid(m)) if m.contains("twice")));
    let mut many = spec("svc", &image);
    many.mounts = (0..melt_runtime::MAX_MOUNTS + 1)
        .map(|i| mount(&dir, &format!("/data/m{i}")))
        .collect();
    assert!(matches!(host.rt().deploy(&many), Err(Error::Invalid(m)) if m.contains("more than")));
}
