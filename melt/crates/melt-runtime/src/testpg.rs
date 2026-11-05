//! Ephemeral Postgres for tests (blueprint ENV-P-005, ENV-D-003, ENV-C-016).
//!
//! Each `TestPg` is a fresh `postgres:16` from the pinned image, on a random 127.0.0.1 port, removed on drop. The
//! image is pinned by digest. Two modes, picked by who runs the test:
//!
//! - root: a container started by melt-runtime's own launcher (no Docker CLI, no daemon), with its port published.
//!   The entrypoint drops to the image's `postgres` user, as under Docker. This is the CI image's path.
//! - any other user: a plain process of that user (`plain`). The image's layers are unpacked into the user's cache,
//!   and `initdb` and `postgres` run directly, pointed at the image's own dynamic loader and libraries by the same
//!   mechanism as the unprivileged tier (`retarget`), with a data directory of their own and a child of the user's
//!   delegated cgroup. No root, namespace, or admin setup is needed.
//!
//! Readiness is a real login, so no Postgres client is needed on the host. Setup SQL goes through `melt-pg`.
//! A test process that died leaves a server behind, and the next one that opens the runtime root removes it.
//! Rootless, the container runs on the host network (a private network needs root), so Postgres is told a free
//! 127.0.0.1 port and no port is published (docs/design/runtime.md, "Host requirements").

pub use crate::plain::Confinement;
pub use crate::testrt::{
    decide, native_refusals, HelperBackend, HelperProfile, NativeObserved, Refusal, BACKEND_VAR,
    NATIVE_OBSERVED,
};
use std::fmt;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};

use crate::health::{HealthCheck, Probe};
use crate::launch::{Container, Network, Published};
use crate::plain;
use crate::service::ServiceSpec;
use crate::testrt;

/// The hang guard of a test cluster: Postgres cancels a statement that runs this long and says so by name
/// ("canceling statement due to statement timeout"). It is generous, because a test cluster shares its CPUs with other
/// clusters and a slow statement under load is not a failure of the test.
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a test's client waits on a socket read. It is above [`STATEMENT_TIMEOUT`], so a slow statement ends with
/// Postgres's own named error and never with the client's `EAGAIN`, which names nothing.
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(330);

/// Generous, because CI hosts and shared dev hosts can be heavily loaded. Readiness normally takes seconds.
const READY_LIMIT: Duration = Duration::from_secs(240);
static START_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Pinned by digest, so a moved tag cannot change what the tests run. The tag is for people.
pub const IMAGE: &str = "registry-1.docker.io/library/postgres:16@sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d";
/// Postgres 16 with the `vector` extension, for a caller whose schema needs pgvector (Superfield's master seed does).
/// Pinned by digest like [`IMAGE`]. It is the same Debian build of Postgres 16, so the programs sit where [`BIN_DIR`]
/// says. The node registry serves it under the name `pgvector/pgvector:pg16` (`.forgectl.yaml`, `ci.oci_registry`).
pub const PGVECTOR_IMAGE: &str = "registry-1.docker.io/pgvector/pgvector:pg16@sha256:7b822b0aac60967beb1ea5e576b8602c94c300a157d187f385ae3e0da199b90a";
/// Make sure [`IMAGE`] is in the user's melt image store, and return that store: an OCI layout directory that
/// `melt deploy` imports from with `layout:`, so a deploy test never pulls by itself. The pull is the one every test
/// uses: from the node registry over plain HTTP when `FORGE_OCI_REGISTRY` is set (and nowhere else), else from the
/// image's own registry. It fails by name when the image cannot be had.
pub fn ensure_image() -> Result<std::path::PathBuf, String> {
    plain::pulled_store(IMAGE)
}

/// The Postgres programs of a pinned image, unpacked in the user's cache, for a test whose subject starts Postgres
/// itself from a bin directory (Superfield's daemon provisioner runs `initdb`, `pg_ctl`, `pg_isready` and `psql`).
/// Every program names the image's own loader and libraries in its headers, so it runs as a plain program of this
/// user. Keep the value alive while the programs run: it holds the passwd view of a uid that has no entry.
pub struct ServerPrograms {
    /// The directory of `initdb`, `pg_ctl`, `postgres`, `pg_isready` and `psql`.
    pub bin_dir: std::path::PathBuf,
    /// Variables a program needs in its environment: the passwd and group view (`NSS_WRAPPER_*`, `LD_PRELOAD`) when
    /// this uid has no passwd entry, as in the CI job. Empty otherwise.
    pub env: Vec<(&'static str, String)>,
    _dir: plain::RunDir,
}

/// The Postgres programs of `image`, such as [`PGVECTOR_IMAGE`]. Fails by name for root, which `initdb` refuses to
/// run as, and when the image cannot be had.
pub fn server_programs(image: &str) -> Result<ServerPrograms, String> {
    if unsafe { libc::geteuid() } == 0 {
        return Err("initdb refuses to run as root: run the test as an ordinary user".into());
    }
    let img = plain::image(image, |_| Ok(()))?;
    let dir = plain::RunDir::new()?;
    let env = match img.identity(&dir.0)? {
        Some(identity) => identity.vars().to_vec(),
        None => Vec::new(),
    };
    Ok(ServerPrograms {
        bin_dir: img.root.join(BIN_DIR.trim_start_matches('/')),
        env,
        _dir: dir,
    })
}

pub const USER: &str = "postgres";
pub const DATABASE: &str = "postgres";
/// The port Postgres listens on inside its container. The host sees a random port.
pub const SERVER_PORT: u16 = 5432;
/// Where the image keeps the Postgres programs.
const BIN_DIR: &str = "/usr/lib/postgresql/16/bin";
const POSTGRES_BIN: &str = "/usr/lib/postgresql/16/bin/postgres";

#[derive(Debug)]
pub enum StartError {
    /// The launcher is missing or refused (a missing prerequisite, no cgroup v2, no image). Tests may not skip on this.
    Unavailable(String),
    /// The container started but Postgres never became ready.
    NotReady(String),
    /// A native backend was requested and a field of the helper's profile is not supported. Nothing was started and
    /// the legacy launcher was not used instead.
    Unsupported(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Unavailable(m) => write!(f, "launcher unavailable: {m}"),
            StartError::NotReady(m) => write!(f, "postgres not ready: {m}"),
            StartError::Unsupported(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for StartError {}

enum Backend {
    /// Root: a container, and its published loopback port.
    Container {
        // Field order is drop order: stop publishing before the container goes.
        published: Option<Published>,
        container: Container,
    },
    /// Any other user: a plain process in the user's cache.
    Plain(plain::Proc),
}

/// How a [`TestPg`] is running. The demo and other callers report this instead of guessing from the uid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestTier {
    /// A container started by the root launcher.
    Container,
    /// A plain process of the invoking user, from the unpacked image layers.
    PlainProcess,
}

impl std::fmt::Display for TestTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TestTier::Container => "container",
            TestTier::PlainProcess => "plain process",
        })
    }
}

pub struct TestPg {
    backend: Backend,
    pub host: &'static str,
    pub port: u16,
    pub password: String,
    /// The harness marker: a random token this process wrote into the cluster at start and keeps only in memory.
    token: String,
}

/// The superuser's role setting that carries the harness marker (`alter role`, because `alter system` refuses a
/// custom name the server has not seen). Every connection testpg makes reads it first.
const MARKER_SETTING: &str = "melt.harness_token";

/// Connect, then prove the cluster is one this harness started. A Postgres with no marker (the demo's, or any other
/// the environment could name) and one with another process's marker are refused, and the error says which.
fn connect_checked(opts: &ConnectOptions, token: &str) -> Result<Connection, String> {
    let mut c = Connection::connect(opts).map_err(|e| e.to_string())?;
    let rows = c
        .query(
            &format!("select current_setting('{MARKER_SETTING}', true)"),
            &[],
        )
        .map_err(|e| e.to_string())?;
    let found = rows
        .rows
        .first()
        .and_then(|r| r[0].clone())
        .unwrap_or_default();
    if found.is_empty() {
        return Err(format!(
            "refused: the Postgres at {}:{} was not started by this test harness (it has no {MARKER_SETTING} marker). \
             testpg only talks to a cluster it started itself",
            opts.host, opts.port
        ));
    }
    if found != token {
        return Err(format!(
            "refused: the Postgres at {}:{} carries another process's {MARKER_SETTING} marker, not this harness's. \
             testpg only talks to a cluster it started itself",
            opts.host, opts.port
        ));
    }
    Ok(c)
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
    /// Whether cgroup limits hold this instance back. `None` for a container, which the launcher limits itself.
    pub fn confinement(&self) -> Option<crate::plain::Confinement> {
        match &self.backend {
            Backend::Plain(p) => Some(p.confinement()),
            _ => None,
        }
    }

    /// The process id of the postmaster when it runs as a plain process, `None` in a container.
    pub fn process_id(&self) -> Option<u32> {
        match &self.backend {
            Backend::Plain(p) => Some(p.pid()),
            _ => None,
        }
    }

    /// The tier this instance runs on.
    pub fn tier(&self) -> TestTier {
        match self.backend {
            Backend::Plain(_) => TestTier::PlainProcess,
            _ => TestTier::Container,
        }
    }

    pub fn start() -> Result<TestPg, StartError> {
        Self::start_image(IMAGE)
    }

    /// The needs of the real Postgres image, for the native backend check: it starts as root and drops to
    /// `postgres`, keeps `PGDATA` on a writable volume, is reached on a loopback port and is ready on a real login.
    pub fn profile(image: &str) -> HelperProfile {
        HelperProfile {
            helper: "testpg",
            image: image.to_string(),
            startup_user: Some("root"),
            needs_image_tree: true,
            needs_data_volume: true,
            loopback_ports: &[SERVER_PORT],
            readiness: "postgres-login",
        }
    }

    /// Start on an explicitly selected backend. [`HelperBackend::Legacy`] is [`TestPg::start_image`]. A native
    /// request is refused by field when any need of [`TestPg::profile`] is unobserved, and never falls back.
    pub fn start_on(backend: HelperBackend, image: &str) -> Result<TestPg, StartError> {
        crate::testrt::decide(
            backend,
            &Self::profile(image),
            &crate::testrt::NATIVE_OBSERVED,
        )
        .map_err(StartError::Unsupported)?;
        Self::start_image(image)
    }

    /// [`TestPg::start_on`] with the backend named by `MELT_TEST_BACKEND`. Unset is the legacy launcher.
    pub fn start_selected(image: &str) -> Result<TestPg, StartError> {
        let backend = HelperBackend::from_env().map_err(StartError::Unsupported)?;
        Self::start_on(backend, image)
    }

    /// [`TestPg::start`] from another pinned Postgres 16 image, such as [`PGVECTOR_IMAGE`]. A reference without a
    /// digest is refused by the pull.
    pub fn start_image(image: &str) -> Result<TestPg, StartError> {
        // One container initialises at a time per test binary. Parallel tests would otherwise start a
        // dozen Postgres instances at once and starve each other on a busy host.
        let _one_at_a_time = START_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let password = random_password().map_err(|e| StartError::Unavailable(e.to_string()))?;
        if plain::applies() {
            return Self::start_plain(password, image);
        }
        let shared = testrt::shared().map_err(StartError::Unavailable)?;
        let image = testrt::image(image).map_err(StartError::Unavailable)?;
        let mut spec = ServiceSpec::new(
            "testpg",
            image,
            HealthCheck {
                probe: Probe::Postgres {
                    port: SERVER_PORT,
                    user: USER.into(),
                    database: DATABASE.into(),
                    password: password.clone(),
                    password_file: String::new(),
                },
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
        let mut pg = TestPg {
            backend: Backend::Container {
                published,
                container,
            },
            host: "127.0.0.1",
            port,
            password,
            token: random_password().map_err(|e| StartError::Unavailable(e.to_string()))?,
        };
        pg.wait_ready(READY_LIMIT)?;
        Ok(pg)
    }

    /// Run Postgres as a plain process of this user: `initdb` and `postgres` straight from the image's unpacked
    /// layers, with the image's own loader and libraries. `initdb` starts `postgres` itself, and gets the same,
    /// because every program of the image names them in its own headers. No entrypoint, no user switch.
    fn start_plain(password: String, image: &str) -> Result<TestPg, StartError> {
        let img = plain::image(image, |_| Ok(())).map_err(StartError::Unavailable)?;
        // Another process may take the port between choosing it and Postgres binding it, so try a few times.
        let mut last = String::new();
        for _ in 0..5 {
            let dir = plain::RunDir::new().map_err(StartError::Unavailable)?;
            let data = dir.0.join("data");
            let pwfile = dir.0.join("pw");
            std::fs::write(&pwfile, &password)
                .map_err(|e| StartError::Unavailable(e.to_string()))?;
            // A uid with no passwd entry gets one from the image's libnss_wrapper.
            let identity = img.identity(&dir.0).map_err(StartError::Unavailable)?;
            // Collation and ctype come from the image's own locale files, found through LOCPATH.
            let env = |c: &mut std::process::Command| {
                c.env("LANG", "C.UTF-8").env("TZ", "UTC");
            };
            let mut init = img
                .command_as(&format!("{BIN_DIR}/initdb"), identity.as_ref())
                .map_err(StartError::Unavailable)?;
            init.arg("-D").arg(&data).args([
                "-U",
                USER,
                "-E",
                "UTF8",
                "--locale=C.UTF-8",
                "--no-sync",
            ]);
            init.arg("--pwfile").arg(&pwfile);
            // Host connections must ask for the password. Local sockets are off, so only TCP is left.
            init.args(["--auth-host=scram-sha-256", "--auth-local=trust"]);
            env(&mut init);
            let out = init
                .current_dir(&dir.0)
                .output()
                .map_err(|e| StartError::Unavailable(format!("initdb: {e}")))?;
            if !out.status.success() {
                return Err(StartError::Unavailable(format!(
                    "initdb failed ({}): {}{}",
                    out.status,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )));
            }
            let _ = std::fs::remove_file(&pwfile);
            let port = plain::free_port().map_err(StartError::Unavailable)?;
            let mut pg = img
                .command_as(POSTGRES_BIN, identity.as_ref())
                .map_err(StartError::Unavailable)?;
            pg.arg("-D").arg(&data);
            for (k, v) in [
                ("listen_addresses", "127.0.0.1"),
                ("unix_socket_directories", ""),
                ("fsync", "off"),
                ("full_page_writes", "off"),
                ("synchronous_commit", "off"),
                // Dynamic shared memory from mmap, not /dev/shm: a loaded host with many clusters ran /dev/shm out
                // ("No space left on device"). A small buffer pool keeps a test cluster light.
                ("dynamic_shared_memory_type", "mmap"),
                ("shared_buffers", "32MB"),
            ] {
                pg.arg("-c").arg(format!("{k}={v}"));
            }
            pg.arg("-c").arg(format!("port={port}"));
            env(&mut pg);
            let proc = plain::spawn(dir, pg).map_err(StartError::Unavailable)?;
            let mut t = TestPg {
                backend: Backend::Plain(proc),
                host: "127.0.0.1",
                port,
                password: password.clone(),
                token: random_password().map_err(|e| StartError::Unavailable(e.to_string()))?,
            };
            match t.wait_ready(READY_LIMIT) {
                Ok(()) => return Ok(t),
                Err(StartError::NotReady(m)) if m.contains("Address already in use") => last = m,
                Err(e) => return Err(e),
            }
        }
        Err(StartError::NotReady(last))
    }

    fn exited(&mut self) -> Option<String> {
        match &mut self.backend {
            Backend::Container { container, .. } => container
                .try_wait()
                .ok()
                .flatten()
                .map(|e| format!("the container exited ({e:?})")),
            Backend::Plain(p) => p.try_wait().map(|e| format!("postgres exited ({e})")),
        }
    }

    fn log_tail(&self) -> String {
        match &self.backend {
            Backend::Container { container, .. } => container.log_tail(4000),
            Backend::Plain(p) => p.log_tail(4000),
        }
    }

    fn options(&self) -> ConnectOptions {
        ConnectOptions {
            host: self.host.into(),
            port: self.port,
            user: USER.into(),
            password: Redacted::new(self.password.clone()),
            database: DATABASE.into(),
            timeout: Some(CLIENT_TIMEOUT),
            statement_timeout: None,
        }
    }

    /// Make [`STATEMENT_TIMEOUT`] the cluster's default and write the harness marker, and wait until a new session
    /// sees the timeout. The marker is written here, before any caller gets the cluster, so no checked connection exists yet.
    fn set_statement_timeout(&self) -> Result<(), StartError> {
        let secs = STATEMENT_TIMEOUT.as_secs();
        let fail = |e: String| StartError::NotReady(format!("statement_timeout: {e}"));
        let raw = |sql: &str| -> Result<(), String> {
            let mut c = Connection::connect(&self.options()).map_err(|e| e.to_string())?;
            c.batch_execute(sql).map_err(|e| e.to_string())?;
            Ok(())
        };
        raw(&format!("alter system set statement_timeout = '{secs}s'")).map_err(fail)?;
        raw(&format!(
            "alter role {USER} set {MARKER_SETTING} = '{}'",
            self.token
        ))
        .map_err(fail)?;
        raw("select pg_reload_conf()").map_err(fail)?;
        let want = format!("{}min", secs / 60);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if self
                .psql("show statement_timeout")
                .is_ok_and(|v| v.trim() == want)
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(fail("the setting never reached a new session".into()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_ready(&mut self, limit: Duration) -> Result<(), StartError> {
        let deadline = Instant::now() + limit;
        let mut last;
        loop {
            if let Some(what) = self.exited() {
                return Err(StartError::NotReady(format!(
                    "{what}. Log tail:\n{}",
                    self.log_tail()
                )));
            }
            // The service's health probe is a startup handshake, so the server accepts logins by now. This asks with the
            // real password.
            let ask = || -> Result<(), String> {
                let mut c = Connection::connect(&self.options()).map_err(|e| e.to_string())?;
                c.batch_execute("select 1").map_err(|e| e.to_string())?;
                Ok(())
            };
            match ask() {
                Ok(()) => return self.set_statement_timeout(),
                Err(e) => last = e,
            }
            if Instant::now() > deadline {
                return Err(StartError::NotReady(format!(
                    "timed out ({last}). Log tail:\n{}",
                    self.log_tail()
                )));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Turn TLS on in this container. A fresh private authority signs a server certificate valid for 127.0.0.1 and
    /// `localhost`, and the authority's certificate is returned as PEM. The keys are made in a scratch directory
    /// that is removed before this returns, and the server's key goes into the container's own file system.
    pub fn enable_tls(&self) -> Result<String, String> {
        let (dir, crt, key) = match &self.backend {
            Backend::Container { .. } => {
                let shared = testrt::shared()?;
                let dir =
                    shared
                        .rt
                        .root()
                        .join(format!("tls-{}-{}", std::process::id(), self.port));
                (
                    dir,
                    "/var/lib/postgresql/tls.crt".to_string(),
                    "/var/lib/postgresql/tls.key".to_string(),
                )
            }
            // The server reads the files where they are, and the run directory removes them with the server.
            Backend::Plain(p) => {
                let dir = p.dir().join("tls");
                let crt = dir.join("tls.crt").to_string_lossy().into_owned();
                let key = dir.join("tls.key").to_string_lossy().into_owned();
                (dir, crt, key)
            }
        };
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let made = self.make_certs(&dir);
        if matches!(self.backend, Backend::Container { .. }) {
            let _ = std::fs::remove_dir_all(&dir);
        }
        let ca = made?;
        self.psql(&format!("alter system set ssl_cert_file = '{crt}'"))?;
        self.psql(&format!("alter system set ssl_key_file = '{key}'"))?;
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
        let ca = std::fs::read_to_string(dir.join("ca.crt")).map_err(|e| e.to_string())?;
        if let Backend::Container { container, .. } = &self.backend {
            // The files go in owned by the image's postgres user, which the server runs as.
            let passwd = container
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
            container
                .put_file("/var/lib/postgresql/tls.key", &key, 0o600, uid, gid)
                .map_err(|e| e.to_string())?;
            container
                .put_file("/var/lib/postgresql/tls.crt", &crt, 0o644, uid, gid)
                .map_err(|e| e.to_string())?;
        }
        Ok(ca)
    }

    /// Run SQL as the superuser. For test setup only. Like `psql -tAc`, the output is the last statement's rows,
    /// one per line, with columns joined by `|` and a NULL shown as nothing.
    pub fn psql(&self, sql: &str) -> Result<String, String> {
        let mut c = connect_checked(&self.options(), &self.token)?;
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
        if let Backend::Container {
            published,
            container,
        } = &mut self.backend
        {
            drop(published.take());
            let _ = container.stop(Duration::from_millis(100));
        }
        // A plain server stops when its `Proc` drops, which also removes its cgroup and run directory.
    }
}

/// Containers of the shared test runtime that exist now. A crashed run's leftovers are removed when the next
/// process opens the runtime root, and this counts what is live.
pub fn running() -> usize {
    if plain::applies() {
        return plain::running();
    }
    testrt::running()
}

/// Open the shared test runtime if it is not open, which removes every container a dead process left behind.
/// Returns how many it removed. Call it before this process starts any, because the sweep runs once per process.
pub fn sweep_orphans() -> usize {
    if plain::applies() {
        return plain::sweep_orphans();
    }
    testrt::shared().map(|s| s.swept).unwrap_or(0)
}

/// The shared test runtime and the pinned Postgres image, for a test that starts its own containers beside the
/// shared cluster (a bridged database and its client, for example). Fails the test loudly, as [`start`] does.
pub fn shared_runtime() -> (&'static crate::service::Runtime, crate::reference::Digest) {
    let shared = testrt::shared().unwrap_or_else(|e| {
        panic!("\n\nPostgres tests require the melt launcher and it is not usable.\n  cause: {e}\n  These tests cannot be skipped.\n")
    });
    let image = testrt::image(IMAGE).unwrap_or_else(|e| panic!("cannot pull {IMAGE}: {e}"));
    (&shared.rt, image)
}

/// Start a `TestPg`, or fail the test loudly. Postgres tests run in a container or not at all.
/// There is no host-Postgres fallback, no connection-string override, and no way to skip: a launcher that cannot run
/// is a test failure with a clear message, so a run can never pass without a real database.
pub fn start() -> TestPg {
    start_image(IMAGE)
}

/// [`start`] from another pinned Postgres 16 image, such as [`PGVECTOR_IMAGE`]. Fails the test loudly, as [`start`] does.
pub fn start_image(image: &str) -> TestPg {
    match TestPg::start_image(image) {
        Ok(pg) => pg,
        Err(e) => panic!(
            "\n\nPostgres tests require the melt launcher and it is not usable.\n  cause: {e}\n  fix: run as an ordinary user whose session has a delegated cgroup (set MELT_TEST_ALLOW_NO_CGROUP=1 to run without limits), or as root on a Linux host with cgroup v2, and make sure the image registry is reachable the first time. Rootless containers need the host prerequisites in docs/design/runtime.md, Host requirements.\n  These tests cannot be skipped.\n"
        ),
    }
}

/// One Postgres for a whole test binary, and a fresh database for each test in it.
///
/// A test that needs the cluster itself (roles, TLS, a restart, how a server stops) keeps calling [`start`]. A test that
/// needs a database does not need a server of its own: it asks the shared cluster for one. The cluster starts on first
/// use and stops when the process exits. Each database is created from a template that holds the migrations, which the
/// first caller builds once, so no test replays them and no test sees another's rows.
pub struct SharedPg {
    pub host: &'static str,
    pub port: u16,
    pub password: String,
    /// The harness marker of the cluster, checked on every connection.
    token: String,
    /// The postmaster's process id when the cluster is a plain process.
    pid: Option<u32>,
    /// Roles a cluster-wide seed creates the same way for every database, which [`SharedPg::database`] tolerates.
    cluster_roles: &'static [&'static str],
    /// Names are unique inside the cluster, which is one process's.
    next: std::sync::atomic::AtomicU64,
    /// Template databases already built, by key. Also serialises `create database`, which locks its template.
    templates: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

/// The clusters' owners, kept here so that the exit hook can stop them. A `static` is never dropped by Rust.
static SHARED_OWNERS: std::sync::Mutex<Vec<TestPg>> = std::sync::Mutex::new(Vec::new());
/// A shared cluster, by the image it runs and the cluster roles it tolerates.
type SharedEntry = (String, &'static [&'static str], &'static SharedPg);
/// The shared clusters of this process, one per image and set of cluster roles. Each is leaked once, on first use.
static SHARED: std::sync::Mutex<Vec<SharedEntry>> = std::sync::Mutex::new(Vec::new());

extern "C" fn stop_shared() {
    if let Ok(mut owners) = SHARED_OWNERS.lock() {
        owners.clear();
    }
}

/// The shared cluster of this test binary, started on first use. Fails the test loudly, as [`start`] does.
pub fn shared() -> &'static SharedPg {
    shared_image(IMAGE, &[])
}

/// The shared cluster of this test binary for another pinned image, such as [`PGVECTOR_IMAGE`], started on first use.
///
/// `cluster_roles` names the roles a seed creates for the whole cluster, the same way every time it runs (Superfield's
/// master seed creates `superfield_admin`). A shared cluster refuses to hand out databases once it holds any other role,
/// as [`shared`] does. A test that creates a role of its own still needs [`start_image`].
pub fn shared_image(image: &str, cluster_roles: &'static [&'static str]) -> &'static SharedPg {
    let mut all = SHARED.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, _, cluster)) = all
        .iter()
        .find(|(i, roles, _)| i == image && *roles == cluster_roles)
    {
        return cluster;
    }
    let pg = start_image(image);
    let cluster: &'static SharedPg = Box::leak(Box::new(SharedPg {
        host: pg.host,
        port: pg.port,
        password: pg.password.clone(),
        token: pg.token.clone(),
        pid: pg.process_id(),
        cluster_roles,
        next: std::sync::atomic::AtomicU64::new(0),
        templates: std::sync::Mutex::new(std::collections::HashMap::new()),
    }));
    let mut owners = SHARED_OWNERS.lock().unwrap_or_else(|p| p.into_inner());
    if owners.is_empty() {
        // SAFETY: `stop_shared` is a plain `extern "C"` function that touches only a static.
        unsafe { libc::atexit(stop_shared) };
    }
    owners.push(pg);
    all.push((image.to_string(), cluster_roles, cluster));
    cluster
}

/// The roles and databases of one test in the shared cluster. Roles and databases belong to the cluster, not to a
/// database, so tests that run at once in one cluster must not share a name. A scope hands out names that end in its own
/// suffix ([`Scope::name`]). Dropping it drops every database and role of the cluster that ends in that suffix, which
/// is idempotent: names that are already gone, from a test that crashed halfway, are skipped.
///
/// It derefs to the cluster, so `scope.host`, `scope.port`, `scope.password` and `scope.psql(..)` work as on a [`TestPg`].
pub struct Scope {
    cluster: &'static SharedPg,
    pub suffix: String,
}

/// A database of the shared cluster, owned by one test. Dropping it drops the database.
pub struct TestDb {
    cluster: &'static SharedPg,
    pub name: String,
}

impl SharedPg {
    fn options(&self, database: &str) -> ConnectOptions {
        ConnectOptions {
            host: self.host.into(),
            port: self.port,
            user: USER.into(),
            password: Redacted::new(self.password.clone()),
            database: database.into(),
            timeout: Some(CLIENT_TIMEOUT),
            statement_timeout: None,
        }
    }

    /// Run SQL as the superuser on the cluster's maintenance database. For test setup only, as [`TestPg::psql`].
    pub fn psql(&self, sql: &str) -> Result<String, String> {
        let mut c = self.connect_to(DATABASE)?;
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

    /// The postmaster's process id when the cluster is a plain process, `None` in a container.
    pub fn process_id(&self) -> Option<u32> {
        self.pid
    }

    /// A connection to `database` that first proves the cluster is the harness's own.
    fn connect_to(&self, database: &str) -> Result<Connection, String> {
        connect_checked(&self.options(database), &self.token)
    }

    fn admin(&self) -> Connection {
        self.connect_to(DATABASE)
            .unwrap_or_else(|e| panic!("connect to the shared test cluster: {e}"))
    }

    /// Roles belong to the cluster, not to a database. A test that creates one (the platform seed does, and so does
    /// melt-data's InitPlan) changes what every other test on the cluster sees: a password, LOGIN, a membership. Such a
    /// test needs a cluster of its own, so a shared cluster refuses to hand out databases once it holds any role.
    fn refuse_cluster_wide_roles(&self) {
        let rows = self
            .admin()
            .query(
                "select rolname from pg_roles where rolname !~ '^pg_' and rolname <> $1 order by 1",
                &[Some(USER)],
            )
            .expect("list the roles of the shared test cluster");
        let names: Vec<String> = rows
            .rows
            .iter()
            .filter_map(|r| r[0].clone())
            .filter(|n| !self.cluster_roles.contains(&n.as_str()))
            .collect();
        assert!(
            names.is_empty(),
            "the shared test cluster holds roles ({}). Roles are cluster-wide, so a test that creates one changes what \
             every other test on the cluster sees. A test that runs the platform seed or InitPlan needs its own \
             cluster: call testpg::start() instead of testpg::shared().",
            names.join(", ")
        );
    }

    fn unique_name(&self, stem: &str) -> String {
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("{stem}_{}_{n}", std::process::id())
    }

    /// A new scope with a suffix no other scope of this process has.
    pub fn scope(&'static self) -> Scope {
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Scope {
            cluster: self,
            suffix: format!("s{}x{n}", std::process::id()),
        }
    }

    /// Drop every database and role whose name ends in `_<suffix>`. Safe to repeat.
    pub fn drop_suffixed(&self, suffix: &str) {
        let Ok(mut c) = Connection::connect(&self.options(DATABASE)) else {
            return;
        };
        let like = format!("%\\_{suffix}");
        for (catalog, column, drop) in [
            ("pg_database", "datname", "database"),
            ("pg_roles", "rolname", "role"),
        ] {
            let found = c.query(
                &format!("select {column} from {catalog} where {column} like $1"),
                &[Some(like.as_str())],
            );
            for row in found.map(|r| r.rows).unwrap_or_default() {
                let name = row[0].clone().unwrap_or_default();
                let Ok(quoted) = melt_pg::escape::quote_ident(&name) else {
                    continue;
                };
                let force = if drop == "database" {
                    " with (force)"
                } else {
                    ""
                };
                let _ = c.batch_execute(&format!("drop {drop} if exists {quoted}{force}"));
            }
        }
    }

    /// An empty database.
    pub fn database(&'static self) -> TestDb {
        self.database_from_template_name("template0", "t")
    }

    /// A database copied from the template `key`. The first caller for a key runs `build` on an empty database,
    /// which becomes the template. Every later caller, on any thread, copies it and runs nothing.
    pub fn database_from(&'static self, key: &str, build: impl FnOnce(&mut Connection)) -> TestDb {
        let template = {
            let mut built = self.templates.lock().unwrap_or_else(|p| p.into_inner());
            if !built.contains_key(key) {
                let name = self.unique_name("tmpl");
                self.admin()
                    .batch_execute(&format!("create database {name} template template0"))
                    .expect("create the template database");
                {
                    let mut c = self
                        .connect_to(&name)
                        .expect("connect to the template database");
                    build(&mut c);
                    // The connection closes here: a template cannot be copied while anyone is connected to it.
                }
                built.insert(key.to_string(), name);
            }
            built[key].clone()
        };
        self.database_from_template_name(&template, "t")
    }

    fn database_from_template_name(&'static self, template: &str, stem: &str) -> TestDb {
        self.refuse_cluster_wide_roles();
        let name = self.unique_name(stem);
        // Copies of one template go one at a time: Postgres locks the template while it copies it.
        let _one = self.templates.lock().unwrap_or_else(|p| p.into_inner());
        self.admin()
            .batch_execute(&format!("create database {name} template {template}"))
            .expect("create a test database");
        TestDb {
            cluster: self,
            name,
        }
    }
}

impl Scope {
    /// `stem` made unique to this scope: `app_rw` becomes `app_rw_s123x4`.
    pub fn name(&self, stem: &str) -> String {
        format!("{stem}_{}", self.suffix)
    }
}

impl std::ops::Deref for Scope {
    type Target = SharedPg;
    fn deref(&self) -> &SharedPg {
        self.cluster
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.cluster.drop_suffixed(&self.suffix);
    }
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Scope {{ suffix: {} }}", self.suffix)
    }
}

impl TestDb {
    /// Connection options for this database, as the cluster's superuser.
    pub fn options(&self) -> ConnectOptions {
        self.cluster.options(&self.name)
    }

    /// A new connection to this database. Keep the `TestDb` alive while it is used: dropping the `TestDb` drops the
    /// database with `force`, which ends the connection.
    pub fn connect(&self) -> Connection {
        self.cluster
            .connect_to(&self.name)
            .expect("connect to the test database")
    }

    pub fn host(&self) -> &'static str {
        self.cluster.host
    }

    pub fn port(&self) -> u16 {
        self.cluster.port
    }

    pub fn password(&self) -> &str {
        &self.cluster.password
    }

    /// The environment a client tool of the pinned image (`pg_dump`, `pg_restore`, `psql`) needs to log in to this
    /// database's cluster: the cluster's password as libpq reads it. It names no host and no port. The caller passes
    /// [`TestDb::host`] and [`TestDb::port`], which are the loopback port of the container this module started, so a
    /// tool given this environment reaches that container and never a Postgres on the host. The libpq variable lives
    /// here, in the container helper, so test files need not name it.
    pub fn client_env(&self) -> Vec<(&'static str, String)> {
        vec![("PGPASSWORD", self.cluster.password.clone())]
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // Best effort: the cluster goes when the process does. `force` ends any session a test left open.
        if let Ok(mut c) = self.cluster.connect_to(DATABASE) {
            let _ = c.batch_execute(&format!(
                "drop database if exists {} with (force)",
                self.name
            ));
        }
    }
}

impl fmt::Debug for TestDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TestDb {{ name: {}, port: {} }}",
            self.name, self.cluster.port
        )
    }
}
