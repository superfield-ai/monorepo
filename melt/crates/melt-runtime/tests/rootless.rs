//! Rootless mode, end to end. These tests run as an ordinary user: a user namespace with subordinate id maps, a
//! cgroup below the user's delegated subtree, and overlayfs inside the user namespace, on the host network. They
//! need the host prerequisites in `docs/design/runtime.md` ("Host requirements"), and `Runtime::open` names each
//! one that is missing, so a host without them fails these tests with that message. They never skip for it.
//!
//! The root-mode tests in `launcher.rs` and `restart.rs` run as root in the privileged CI image. Run as root, the
//! tests here only check which mode the process gets, because rootless mode is for ordinary users.
//!
//! Run them from the one stable directory the AppArmor profile names: `melt/scripts/test-rootless.sh`.

mod support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use melt_runtime::{
    Digest, Error, HealthCheck, Mode, Network, Runtime, RuntimeConfig, ServiceSpec, Tier,
};
use support::{hello_image, write_image, TempDir};

fn euid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn ordinary_user() -> bool {
    euid() != 0
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Host {
    rt: Runtime,
    layout: TempDir,
}

impl Host {
    fn new(tag: &str) -> Host {
        // A fixed root per test, on the target directory's file system (ext4 or xfs, not overlayfs), so the
        // unpacked layers are reused between runs.
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rootless-{tag}"));
        let rt = Runtime::open(RuntimeConfig {
            root,
            cgroup_root: PathBuf::from(format!("melt-rootless-{tag}")),
        })
        .unwrap_or_else(|e| panic!("{e}"));
        // `Runtime::open` falls through to a lower tier when the host lacks a prerequisite. These tests are about
        // the rootless tier, so that is a failure here, and the notes name what is missing.
        assert_eq!(
            rt.tier(),
            Tier::Rootless,
            "this host did not give the rootless tier:\n{}",
            rt.notes().join("\n")
        );
        Host {
            rt,
            layout: TempDir::new(&format!("rootless-{tag}-layout")),
        }
    }

    fn add(&self) -> Digest {
        let built = write_image(self.layout.path(), &hello_image("a"));
        self.rt
            .store()
            .import_layout(self.layout.path(), &built.reference("hello"))
            .unwrap()
    }
}

fn spec(name: &str, image: &Digest, port: u16) -> ServiceSpec {
    let mut s = ServiceSpec::new(name, image.clone(), HealthCheck::http(port, "/healthz"));
    s.network = Network::Host;
    s.env = vec![("PORT".into(), port.to_string())];
    s.stop_grace = Duration::from_secs(5);
    s
}

fn info(host: &Host, name: &str, port: u16) -> HashMap<String, String> {
    let (status, body) = host
        .rt
        .with_container(name, |c| c.http_get(port, "/info", Duration::from_secs(5)))
        .unwrap()
        .unwrap();
    assert_eq!(status, 200, "{body}");
    body.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn the_mode_follows_who_runs_the_process() {
    let want = if euid() == 0 {
        Mode::Root
    } else {
        Mode::Rootless
    };
    assert_eq!(Mode::from_euid(), want);
}

#[test]
fn a_service_runs_rootless_as_the_mapped_root_and_stops_cleanly() {
    if !ordinary_user() {
        return;
    }
    let host = Host::new("mapped-root");
    assert_eq!(host.rt.mode(), Mode::Rootless);
    let port = free_port();
    let image = host.add();
    let deployed = host.rt.deploy(&spec("hello", &image, port)).unwrap();
    // The service is root inside its user namespace, and the host sees it as this user.
    let seen = info(&host, "hello", port);
    assert_eq!(seen["uid"], "0");
    assert_eq!(seen["pid"], "1");
    let owner = std::fs::metadata(format!("/proc/{}", deployed.pid))
        .map(|m| std::os::unix::fs::MetadataExt::uid(&m))
        .unwrap();
    assert_eq!(
        owner,
        euid(),
        "PID 1 of a rootless container belongs to the host user"
    );
    // Its cgroup is below the one systemd delegated, and it is gone after stop.
    let cg = host.rt.status("hello").unwrap().cgroup.unwrap();
    assert!(cg.starts_with(host.rt.cgroup_root()), "{}", cg.display());
    let exit = host.rt.stop("hello").unwrap();
    assert!(exit.is_clean(), "{exit:?}");
    assert!(!cg.exists());
}

#[test]
fn a_service_drops_to_a_subordinate_user() {
    if !ordinary_user() {
        return;
    }
    // This is the root-to-postgres drop in small: PID 1 starts as the mapped root and switches to another id,
    // which only works when the subordinate range is mapped. With no map, setresuid fails with EINVAL.
    let host = Host::new("drop-user");
    let port = free_port();
    let image = host.add();
    let mut s = spec("hello", &image, port);
    s.user = Some("1000:1000".into());
    host.rt.deploy(&s).unwrap();
    let seen = info(&host, "hello", port);
    assert_eq!(seen["uid"], "1000");
    assert_eq!(seen["gid"], "1000");
    host.rt.stop("hello").unwrap();
}

#[test]
fn a_private_network_is_refused_rootless() {
    if !ordinary_user() {
        return;
    }
    let host = Host::new("private-net");
    let image = host.add();
    let mut s = spec("hello", &image, free_port());
    s.network = Network::Private;
    match host.rt.deploy(&s) {
        Err(Error::Unsupported(m)) => assert!(m.contains("host network"), "{m}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[test]
fn files_go_into_and_come_out_of_a_container_as_its_user() {
    if !ordinary_user() {
        return;
    }
    let host = Host::new("put-file");
    let port = free_port();
    let image = host.add();
    host.rt.deploy(&spec("hello", &image, port)).unwrap();
    host.rt
        .with_container("hello", |c| {
            c.put_file("/dev/shm/from-host", b"hello", 0o600, 1000, 1000)
                .unwrap();
            assert_eq!(c.read_file("/dev/shm/from-host").unwrap(), b"hello");
        })
        .unwrap();
    host.rt.stop("hello").unwrap();
}

#[test]
fn removing_a_layer_owned_by_subordinate_ids_works() {
    if !ordinary_user() {
        return;
    }
    // gc deletes the unpacked layers of an image no service uses. The host user does not own their files.
    let host = Host::new("gc");
    let image = host.add();
    // Unpack the layers by running the image once without recording a service, then let gc remove them.
    let container = host.rt.run(&spec("hello", &image, free_port())).unwrap();
    container.stop(Duration::from_secs(5)).unwrap();
    let report = host.rt.gc().unwrap();
    assert!(report.layers_removed > 0, "{report:?}");
}
