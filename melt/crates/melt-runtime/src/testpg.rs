//! Ephemeral Postgres for tests (blueprint ENV-P-005, ENV-D-003, ENV-C-016).
//!
//! Each `TestPg` is a fresh `postgres:16` container started by melt-runtime's own launcher (no Docker CLI, no
//! daemon), with its port published on a random 127.0.0.1 port, and removed on drop. The image is pinned by digest
//! and pulled into the shared test runtime once (`testrt`). The entrypoint drops to the image's `postgres` user, as under Docker.
//! Readiness is a real login, so no Postgres client is needed on the host. Setup SQL goes through `melt-pg`.
//! The launcher needs root or the rootless prerequisites, and cgroup v2 (docs/design/runtime.md, "Host requirements").
//! Rootless, the container runs on the host network (a private network needs root), so Postgres is told a free
//! 127.0.0.1 port and no port is published.
//! A test process that died leaves a container behind, and the next one that opens the runtime root removes it.

use std::fmt;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};

use crate::health::{HealthCheck, Probe};
use crate::launch::{Container, Network, Published};
use crate::service::ServiceSpec;
use crate::testrt;

/// Generous, because CI hosts and shared dev hosts can be heavily loaded. Readiness normally takes seconds.
const READY_LIMIT: Duration = Duration::from_secs(240);
static START_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Pinned by digest, so a moved tag cannot change what the tests run. The tag is for people.
pub const IMAGE: &str = "registry-1.docker.io/library/postgres:16@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d";
pub const USER: &str = "postgres";
pub const DATABASE: &str = "postgres";
/// The port Postgres listens on inside its container. The host sees a random port.
const SERVER_PORT: u16 = 5432;

#[derive(Debug)]
pub enum StartError {
    /// The launcher is missing or refused (a missing prerequisite, no cgroup v2, no image). Tests may not skip on this.
    Unavailable(String),
    /// The container started but Postgres never became ready.
    NotReady(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Unavailable(m) => write!(f, "launcher unavailable: {m}"),
            StartError::NotReady(m) => write!(f, "postgres not ready: {m}"),
        }
    }
}

impl std::error::Error for StartError {}

pub struct TestPg {
    // Field order is drop order: stop publishing before the container goes.
    published: Option<Published>,
    container: Container,
    pub host: &'static str,
    pub port: u16,
    pub password: String,
}

/// A loopback port nothing listens on now. Another process could take it before the server does, which the
/// readiness check then reports.
fn free_loopback_port() -> std::io::Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(l.local_addr()?.port())
}

/// A fresh password from the operating system's randomness, through `getrandom`.
pub(crate) fn random_password() -> std::io::Result<String> {
    let mut raw = [0u8; 12];
    getrandom::fill(&mut raw).map_err(std::io::Error::other)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

impl TestPg {
    pub fn start() -> Result<TestPg, StartError> {
        // One container initialises at a time per test binary. Parallel tests would otherwise start a
        // dozen Postgres instances at once and starve each other on a busy host.
        let _one_at_a_time = START_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let password = random_password().map_err(|e| StartError::Unavailable(e.to_string()))?;
        let shared = testrt::shared().map_err(StartError::Unavailable)?;
        let image = testrt::image(IMAGE).map_err(StartError::Unavailable)?;
        let mut spec = ServiceSpec::new(
            "testpg",
            image,
            HealthCheck {
                probe: Probe::Tcp { port: SERVER_PORT },
                timeout: Duration::from_secs(2),
                interval: Duration::from_millis(200),
                deadline: READY_LIMIT,
            },
        );
        spec.env = vec![
            ("POSTGRES_PASSWORD".into(), password.clone()),
            // initdb trusts 127.0.0.1 by default. The published port connects from there, inside the container, so
            // without this every login would skip the password. Local sockets stay trusted for the entrypoint.
            (
                "POSTGRES_INITDB_ARGS".into(),
                "--auth-host=scram-sha-256".into(),
            ),
        ];
        // The image's entrypoint starts as root, makes its directories, and drops to `postgres` itself, as it does
        // under Docker. Starting as `postgres` fails: /run is an empty tmpfs there, and the entrypoint's own psql
        // ignores PGHOST. So the spec keeps the image's user. The named-user override is tested in launcher.rs.
        spec.read_only_root = false;
        spec.stop_grace = Duration::from_millis(100);
        let rootless = testrt::rootless();
        let mut host_port = None;
        if rootless {
            // Host network: pick a free loopback port for Postgres itself, and bind it to loopback only. The
            // entrypoint still starts as root in the user namespace and drops to `postgres` (a subordinate id).
            let port = free_loopback_port().map_err(|e| StartError::Unavailable(e.to_string()))?;
            spec.network = Network::Host;
            spec.args = Some(
                [
                    "postgres",
                    "-c",
                    &format!("port={port}"),
                    "-c",
                    "listen_addresses=127.0.0.1",
                ]
                .iter()
                .map(|a| a.to_string())
                .collect(),
            );
            spec.health.probe = Probe::Tcp { port };
            host_port = Some(port);
        }
        let container = shared
            .rt
            .run(&spec)
            .map_err(|e| StartError::Unavailable(e.to_string()))?;
        // From here on, Drop stops the container even if setup fails.
        let (published, port) = match host_port {
            Some(port) => (None, port),
            None => {
                let published = container
                    .publish_loopback(SERVER_PORT)
                    .map_err(|e| StartError::NotReady(e.to_string()))?;
                let port = published.port();
                (Some(published), port)
            }
        };
        let pg = TestPg {
            published,
            container,
            host: "127.0.0.1",
            port,
            password,
        };
        pg.wait_ready(READY_LIMIT)?;
        Ok(pg)
    }

    fn options(&self) -> ConnectOptions {
        ConnectOptions {
            host: self.host.into(),
            port: self.port,
            user: USER.into(),
            password: Redacted::new(self.password.clone()),
            database: DATABASE.into(),
            timeout: Some(Duration::from_secs(30)),
        }
    }

    fn wait_ready(&self, limit: Duration) -> Result<(), StartError> {
        let deadline = Instant::now() + limit;
        let mut last;
        loop {
            if let Ok(Some(exit)) = self.container.try_wait() {
                return Err(StartError::NotReady(format!(
                    "the container exited ({exit:?}). Log tail:\n{}",
                    self.container.log_tail(4000)
                )));
            }
            // Postgres restarts once during first init, so ask twice in a row.
            let ask = || -> Result<(), String> {
                let mut c = Connection::connect(&self.options()).map_err(|e| e.to_string())?;
                c.batch_execute("select 1").map_err(|e| e.to_string())?;
                Ok(())
            };
            match ask() {
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(500));
                    match ask() {
                        Ok(()) => return Ok(()),
                        Err(e) => last = e,
                    }
                }
                Err(e) => last = e,
            }
            if Instant::now() > deadline {
                return Err(StartError::NotReady(format!(
                    "timed out ({last}). Log tail:\n{}",
                    self.container.log_tail(4000)
                )));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Turn TLS on in this container. A fresh private authority signs a server certificate valid for 127.0.0.1 and
    /// `localhost`, and the authority's certificate is returned as PEM. The keys are made in a scratch directory
    /// that is removed before this returns, and the server's key goes into the container's own file system.
    pub fn enable_tls(&self) -> Result<String, String> {
        let shared = testrt::shared()?;
        let dir = shared
            .rt
            .root()
            .join(format!("tls-{}-{}", std::process::id(), self.port));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let made = self.make_certs(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let ca = made?;
        self.psql("alter system set ssl_cert_file = '/var/lib/postgresql/tls.crt'")?;
        self.psql("alter system set ssl_key_file = '/var/lib/postgresql/tls.key'")?;
        self.psql("alter system set ssl = on")?;
        self.psql("select pg_reload_conf()")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if self.psql("show ssl").is_ok_and(|v| v.trim() == "on") {
                break;
            }
            if Instant::now() > deadline {
                return Err("ssl never turned on".into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(ca)
    }

    fn make_certs(&self, dir: &std::path::Path) -> Result<String, String> {
        let openssl = |args: &[&str]| -> Result<(), String> {
            let out = std::process::Command::new("openssl")
                .args(args)
                .current_dir(dir)
                .output()
                .map_err(|e| format!("openssl: {e}"))?;
            if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "openssl {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                ))
            }
        };
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "2",
            "-keyout",
            "ca.key",
            "-out",
            "ca.crt",
            "-subj",
            "/CN=melt-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ])?;
        openssl(&[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "tls.key",
            "-out",
            "tls.csr",
            "-subj",
            "/CN=localhost",
        ])?;
        std::fs::write(
            dir.join("ext.cnf"),
            "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nkeyUsage=digitalSignature,keyEncipherment\n",
        )
        .map_err(|e| e.to_string())?;
        openssl(&[
            "x509",
            "-req",
            "-in",
            "tls.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "tls.crt",
            "-days",
            "2",
            "-extfile",
            "ext.cnf",
        ])?;
        // The files go in owned by the image's postgres user, which the server runs as.
        let passwd = self
            .container
            .read_file("/etc/passwd")
            .map_err(|e| e.to_string())?;
        let passwd = String::from_utf8_lossy(&passwd).into_owned();
        let (uid, gid): (u32, u32) = passwd
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split(':').collect();
                if f.first() != Some(&"postgres") {
                    return None;
                }
                Some((f.get(2)?.parse().ok()?, f.get(3)?.parse().ok()?))
            })
            .next()
            .ok_or("the image has no postgres user")?;
        let key = std::fs::read(dir.join("tls.key")).map_err(|e| e.to_string())?;
        let crt = std::fs::read(dir.join("tls.crt")).map_err(|e| e.to_string())?;
        self.container
            .put_file("/var/lib/postgresql/tls.key", &key, 0o600, uid, gid)
            .map_err(|e| e.to_string())?;
        self.container
            .put_file("/var/lib/postgresql/tls.crt", &crt, 0o644, uid, gid)
            .map_err(|e| e.to_string())?;
        std::fs::read_to_string(dir.join("ca.crt")).map_err(|e| e.to_string())
    }

    /// Run SQL as the superuser. For test setup only. Like `psql -tAc`, the output is the last statement's rows,
    /// one per line, with columns joined by `|` and a NULL shown as nothing.
    pub fn psql(&self, sql: &str) -> Result<String, String> {
        let mut c = Connection::connect(&self.options()).map_err(|e| e.to_string())?;
        let rows = c.batch_execute(sql).map_err(|e| e.to_string())?;
        Ok(rows
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.clone().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

impl fmt::Debug for TestPg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TestPg {{ port: {}, password: [redacted] }}", self.port)
    }
}

impl Drop for TestPg {
    fn drop(&mut self) {
        drop(self.published.take());
        let _ = self.container.stop(Duration::from_millis(100));
    }
}

/// Containers of the shared test runtime that exist now. A crashed run's leftovers are removed when the next
/// process opens the runtime root, and this counts what is live.
pub fn running() -> usize {
    testrt::running()
}

/// Open the shared test runtime if it is not open, which removes every container a dead process left behind.
/// Returns how many it removed. Call it before this process starts any, because the sweep runs once per process.
pub fn sweep_orphans() -> usize {
    testrt::shared().map(|s| s.swept).unwrap_or(0)
}

/// Start a `TestPg`, or fail the test loudly. Postgres tests run in a container or not at all.
/// There is no host-Postgres fallback, no connection-string override, and no way to skip: a launcher that cannot run
/// is a test failure with a clear message, so a run can never pass without a real database.
pub fn start() -> TestPg {
    match TestPg::start() {
        Ok(pg) => pg,
        Err(e) => panic!(
            "\n\nPostgres tests require the melt launcher and it is not usable.\n  cause: {e}\n  fix: run as root on a Linux host with cgroup v2 (the privileged CI image does), or as an ordinary user on a host that meets the rootless prerequisites (docs/design/runtime.md, Host requirements), and make sure the image registry is reachable the first time.\n  These tests cannot be skipped.\n"
        ),
    }
}
