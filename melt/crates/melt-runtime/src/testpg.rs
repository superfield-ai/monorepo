//! Ephemeral Postgres for tests (blueprint ENV-P-005, ENV-D-003, ENV-C-016).
//!
//! Each `TestPg` is a fresh container on a random 127.0.0.1 port, removed on drop. This is the same
//! DIY pattern the other superfield repos use (`monorepo/packages/db/pg-container.ts`): `docker run`,
//! a random published port, a readiness poll, and removal. Readiness runs `pg_isready` inside the
//! container, so no Postgres client is needed on the host.
//! Containers carry the label `melt-test=1` so `sweep_orphans` can remove any left by a crashed run.

use std::fmt;
use std::process::Command;
use std::time::{Duration, Instant};

/// Generous, because CI hosts and shared dev hosts can be heavily loaded. Readiness normally takes seconds.
const READY_LIMIT: Duration = Duration::from_secs(240);
static START_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub const LABEL: &str = "melt-test=1";
pub const IMAGE: &str = "postgres:16";
pub const USER: &str = "postgres";
pub const DATABASE: &str = "postgres";

#[derive(Debug)]
pub enum StartError {
    /// Docker is missing or refused. Tests may skip on this.
    Unavailable(String),
    /// The container started but Postgres never became ready.
    NotReady(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Unavailable(m) => write!(f, "docker unavailable: {m}"),
            StartError::NotReady(m) => write!(f, "postgres not ready: {m}"),
        }
    }
}

impl std::error::Error for StartError {}

pub struct TestPg {
    id: String,
    pub host: &'static str,
    pub port: u16,
    pub password: String,
}

pub(crate) fn docker(args: &[&str]) -> Result<String, String> {
    let out = Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// A fresh password from the operating system's randomness, through `getrandom`.
pub(crate) fn random_password() -> std::io::Result<String> {
    let mut raw = [0u8; 12];
    getrandom::fill(&mut raw).map_err(std::io::Error::other)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// Read the host port from `docker port` output such as `127.0.0.1:49153`.
pub fn parse_port(output: &str) -> Option<u16> {
    output
        .lines()
        .next()?
        .rsplit(':')
        .next()?
        .trim()
        .parse()
        .ok()
}

impl TestPg {
    pub fn start() -> Result<TestPg, StartError> {
        // One container initialises at a time per test binary. Parallel tests would otherwise start a
        // dozen Postgres instances at once and starve each other on a busy host.
        let _one_at_a_time = START_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let password = random_password().map_err(|e| StartError::Unavailable(e.to_string()))?;
        let env = format!("POSTGRES_PASSWORD={password}");
        let id = docker(&[
            "run",
            "-d",
            "--rm",
            "--label",
            LABEL,
            "-e",
            &env,
            "-p",
            "127.0.0.1::5432",
            IMAGE,
        ])
        .map_err(StartError::Unavailable)?;
        // From here on, Drop removes the container even if setup fails.
        let mut pg = TestPg {
            id,
            host: "127.0.0.1",
            port: 0,
            password,
        };
        let mapped = docker(&["port", &pg.id, "5432/tcp"]).map_err(StartError::NotReady)?;
        pg.port = parse_port(&mapped)
            .ok_or_else(|| StartError::NotReady(format!("bad port output {mapped:?}")))?;
        pg.wait_ready(READY_LIMIT)?;
        Ok(pg)
    }

    fn wait_ready(&self, limit: Duration) -> Result<(), StartError> {
        let deadline = Instant::now() + limit;
        loop {
            // Postgres restarts once during first init, so ask twice in a row.
            let ok = |_: ()| {
                docker(&[
                    "exec",
                    &self.id,
                    "pg_isready",
                    "-h",
                    "127.0.0.1",
                    "-U",
                    USER,
                ])
                .is_ok()
            };
            if ok(()) {
                std::thread::sleep(Duration::from_millis(500));
                if ok(()) {
                    return Ok(());
                }
            }
            if Instant::now() > deadline {
                return Err(StartError::NotReady("timed out".into()));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// Turn TLS on in this container. A fresh private authority signs a server certificate valid for 127.0.0.1 and
    /// `localhost`, and the authority's certificate is returned as PEM. Everything is made inside the container, so no
    /// key material touches the host.
    pub fn enable_tls(&self) -> Result<String, String> {
        let sh = |script: &str| docker(&["exec", "-u", "root", &self.id, "sh", "-c", script]);
        sh("cd /var/lib/postgresql && \
            openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout ca.key -out ca.crt -subj /CN=melt-test-ca -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign && \
            openssl req -newkey rsa:2048 -nodes -keyout tls.key -out tls.csr -subj /CN=localhost && \
            printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\\nbasicConstraints=CA:FALSE\\nextendedKeyUsage=serverAuth\\nkeyUsage=digitalSignature,keyEncipherment\\n' > ext.cnf && \
            openssl x509 -req -in tls.csr -CA ca.crt -CAkey ca.key -CAcreateserial -out tls.crt -days 2 -extfile ext.cnf && \
            chown postgres:postgres tls.key tls.crt && chmod 600 tls.key")?;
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
        docker(&["exec", &self.id, "cat", "/var/lib/postgresql/ca.crt"])
    }

    /// Run SQL as the superuser inside the container. For test setup only.
    pub fn psql(&self, sql: &str) -> Result<String, String> {
        docker(&[
            "exec",
            &self.id,
            "psql",
            "-U",
            USER,
            "-d",
            DATABASE,
            "-v",
            "ON_ERROR_STOP=1",
            "-tAc",
            sql,
        ])
    }
}

impl fmt::Debug for TestPg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TestPg {{ port: {}, password: [redacted] }}", self.port)
    }
}

impl Drop for TestPg {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.id]);
    }
}

/// Remove every container carrying the melt test label. Returns how many were removed.
pub fn sweep_orphans() -> usize {
    let ids = docker(&["ps", "-aq", "--filter", &format!("label={LABEL}")]).unwrap_or_default();
    ids.split_whitespace()
        .filter(|id| docker(&["rm", "-f", id]).is_ok())
        .count()
}

/// Start a `TestPg`, or fail the test loudly. Postgres tests run in a container or not at all.
/// There is no host-Postgres fallback, no connection-string override, and no way to skip: a missing
/// Docker is a test failure with a clear message, so a run can never pass without a real database.
pub fn start() -> TestPg {
    match TestPg::start() {
        Ok(pg) => pg,
        Err(e) => panic!(
            "\n\nPostgres tests require Docker and it is not usable.\n  cause: {e}\n  fix: install Docker, start the daemon, and make sure this user can run `docker ps`.\n  These tests cannot be skipped.\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_parsing() {
        assert_eq!(parse_port("127.0.0.1:49153\n"), Some(49153));
        assert_eq!(parse_port("0.0.0.0:5432\n[::]:5432"), Some(5432));
        assert_eq!(parse_port(""), None);
        assert_eq!(parse_port("nonsense"), None);
    }

    #[test]
    fn debug_hides_password() {
        let pg = TestPg {
            id: "x".into(),
            host: "127.0.0.1",
            port: 1,
            password: "hunter2".into(),
        };
        assert!(!format!("{pg:?}").contains("hunter2"));
        std::mem::forget(pg); // no real container to remove
    }
}
