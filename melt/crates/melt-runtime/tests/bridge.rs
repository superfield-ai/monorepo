//! The bridge network, root tier (docs/design/runtime.md, "Bridge network"). A database and its app share a private
//! bridge. The app reaches the database by name. The host cannot reach the database, and a container that the
//! database does not name cannot reach it by address either.
//!
//! These need root with CAP_SYS_ADMIN, cgroup v2, overlayfs, and the host's `ip`, `nsenter`, and `nft`. As an
//! ordinary user each test fails with the cause, and none skips. Run them as root on a host that opts in:
//!   sudo -E cargo test -p melt-runtime --test bridge
//!
//! Each test checks those prerequisites before it touches the shared runtime, and fails at once naming every one
//! that is missing. Opening the shared runtime can wait on another process's root lock or on a registry pull, so
//! that wait has a bound too, and a stall fails with a named timeout instead of holding the test binary.
//!
//! Defeat run: change `DB_NETWORK` to `Network::Host` and the reachability test fails, because a host-network
//! database has no bridge address to reach. Remove the `require_bridge_prerequisites` call and an ordinary user's
//! run reaches the shared runtime first: it pulls the image or waits for the root lock before any refusal.

use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use melt_runtime::testpg::{self, SERVER_PORT};
use melt_runtime::{Container, Exit, HealthCheck, Network, Probe, Runtime, ServiceSpec};

/// The tests share one runtime, so they take turns.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner())
}

const DB: &str = "bridge-db";
const APP: &str = "bridge-app";
const STRANGER: &str = "bridge-stranger";
const DB_NETWORK: Network = Network::Bridge;

/// How long opening the shared runtime and pulling the Postgres image may take before the test fails by name.
const RUNTIME_BOUND: Duration = Duration::from_secs(10 * 60);
/// The CAP_SYS_ADMIN bit of `CapEff` in `/proc/self/status`.
const CAP_SYS_ADMIN: u32 = 21;

/// The prerequisites from the header this process lacks, each named with what to do about it.
fn missing_bridge_prerequisites() -> Vec<String> {
    let mut missing = Vec::new();
    // SAFETY: geteuid takes no arguments.
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        missing.push(format!(
            "root: this process runs as uid {euid}; veth pairs and a bridge need root (sudo -E cargo test -p melt-runtime --test bridge)"
        ));
    }
    let cap_eff = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("CapEff:"))
                .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        });
    match cap_eff {
        Some(c) if c & (1 << CAP_SYS_ADMIN) != 0 => {}
        Some(_) => missing.push("CAP_SYS_ADMIN: it is not in this process's effective set".into()),
        None => missing.push("CAP_SYS_ADMIN: /proc/self/status has no readable CapEff line".into()),
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        missing.push("cgroup v2: /sys/fs/cgroup/cgroup.controllers does not exist".into());
    }
    let overlay = std::fs::read_to_string("/proc/filesystems").is_ok_and(|s| {
        s.lines()
            .any(|l| l.split_whitespace().last() == Some("overlay"))
    });
    if !overlay {
        missing.push("overlayfs: /proc/filesystems does not list overlay".into());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for tool in ["ip", "nsenter", "nft"] {
        if !std::env::split_paths(&path).any(|d| d.join(tool).is_file()) {
            missing.push(format!("the host's `{tool}`: it is not on PATH"));
        }
    }
    missing
}

/// Fail the test at once, never skip it, when the host lacks a prerequisite of the root bridge tier.
fn require_bridge_prerequisites() {
    let missing = missing_bridge_prerequisites();
    assert!(
        missing.is_empty(),
        "the bridge tests cover melt-runtime's root tier and cannot be skipped. This host lacks:\n  - {}",
        missing.join("\n  - ")
    );
}

/// The shared runtime and the Postgres image, or a failure named for the stall when they take longer than
/// [`RUNTIME_BOUND`].
fn shared_runtime_bounded() -> (&'static Runtime, melt_runtime::Digest) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::panic::catch_unwind(testpg::shared_runtime));
    });
    match rx.recv_timeout(RUNTIME_BOUND) {
        Ok(Ok(shared)) => shared,
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!(
            "timeout: the shared runtime did not open and pull the Postgres image within {RUNTIME_BOUND:?}. Another \
             test process may hold the runtime root's lock, or the image registry may be stalled"
        ),
    }
}

/// A bridged `ServiceSpec` of the Postgres image. `run` does not wait for the health check, so its probe is unused.
fn spec(image: &melt_runtime::Digest, name: &str, network: Network, peers: &[&str]) -> ServiceSpec {
    let mut s = ServiceSpec::new(
        name,
        image.clone(),
        HealthCheck {
            probe: Probe::Tcp { port: SERVER_PORT },
            timeout: Duration::from_secs(2),
            interval: Duration::from_millis(200),
            deadline: Duration::from_secs(240),
        },
    );
    s.network = network;
    s.peers = peers.iter().map(|p| p.to_string()).collect();
    s.read_only_root = false;
    s.stop_grace = Duration::from_millis(100);
    s
}

/// The argument list of a container that asks Postgres for `select 1` at `host`. It exits 0 only when it gets an
/// answer, and retries for `attempts` seconds at most.
fn ask(host: &str, attempts: u32) -> Vec<String> {
    let conninfo = format!("host={host} port={SERVER_PORT} user=postgres connect_timeout=3");
    let script = format!(
        "i=0; until psql \"{conninfo}\" -w -c 'select 1' >/dev/null 2>&1; do \
         i=$((i+1)); [ $i -ge {attempts} ] && {{ echo no answer from {host} >&2; exit 3; }}; sleep 1; done"
    );
    vec!["sh".into(), "-c".into(), script]
}

/// Wait for a container to end, or fail the test with its log.
fn wait_exit(c: &Container, limit: Duration) -> Exit {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(e) = c.try_wait().expect("try_wait") {
            return e;
        }
        if Instant::now() > deadline {
            panic!(
                "{} did not end within {limit:?}:\n{}",
                c.id(),
                c.log_tail(2048)
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn an_app_reaches_postgres_by_name_and_the_host_cannot() {
    require_bridge_prerequisites();
    let _alone = alone();
    let (rt, image): (&Runtime, _) = shared_runtime_bounded();

    let mut db_spec = spec(&image, DB, DB_NETWORK, &[APP]);
    db_spec.env = vec![("POSTGRES_HOST_AUTH_METHOD".into(), "trust".into())];
    let db = rt.run(&db_spec).expect("start the database");
    let db_addr = db
        .address()
        .expect("a bridged database holds a bridge address");

    // The app names the database, and the database names the app. The app reaches it by name.
    let app = rt
        .run(&{
            let mut s = spec(&image, APP, Network::Bridge, &[DB]);
            s.args = Some(ask(DB, 120));
            s
        })
        .expect("start the app");
    let app_exit = wait_exit(&app, Duration::from_secs(300));
    assert!(
        app_exit.is_clean(),
        "the app must reach the database by name: {app_exit:?}\n{}",
        app.log_tail(4096)
    );

    // A container the database does not name cannot reach it by address. The policy drops its frames. The app ran
    // first, so the database was answering, and exit 3 is the stranger's own "no answer" line, not a database that
    // was still starting.
    let stranger = rt
        .run(&{
            let mut s = spec(&image, STRANGER, Network::Bridge, &[]);
            s.args = Some(ask(&db_addr.to_string(), 1));
            s
        })
        .expect("start the stranger");
    let stranger_exit = wait_exit(&stranger, Duration::from_secs(60));
    assert_eq!(
        stranger_exit,
        Exit::Code(3),
        "a container the database does not name must not reach it:\n{}",
        stranger.log_tail(2048)
    );

    // The host has no route into the bridge, so its connect fails. A timeout counts as a failure too.
    let host = TcpStream::connect_timeout(
        &SocketAddr::from((db_addr, SERVER_PORT)),
        Duration::from_secs(3),
    );
    assert!(
        host.is_err(),
        "the host must not reach the bridged database at {db_addr}"
    );
}
