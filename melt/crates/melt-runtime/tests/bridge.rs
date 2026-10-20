//! The bridge network, root tier (docs/design/runtime.md, "Bridge network"). A database and its app share a private
//! bridge. The app reaches the database by name. The host cannot reach the database, and a container that the
//! database does not name cannot reach it by address either.
//!
//! These need root with CAP_SYS_ADMIN, cgroup v2, overlayfs, and the host's `ip`, `nsenter`, and `nft`. As an
//! ordinary user each test fails with the cause, and none skips. Run them as root on a host that opts in:
//!   sudo -E cargo test -p melt-runtime --test bridge
//!
//! Defeat run: change `DB_NETWORK` to `Network::Host` and the reachability test fails, because a host-network
//! database has no bridge address to reach.

use std::net::{SocketAddr, TcpStream};
use std::sync::{Mutex, MutexGuard};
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
    let _alone = alone();
    let (rt, image): (&Runtime, _) = testpg::shared_runtime();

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
