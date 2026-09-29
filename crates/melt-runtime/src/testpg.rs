//! Ephemeral Postgres for tests (blueprint ENV-P-005, ENV-D-003, ENV-C-016).
//!
//! Each `TestPg` is a fresh container on a random 127.0.0.1 port, removed on drop.
//! Containers carry the label `melt-test=1` so `sweep_orphans` can remove any left by a crashed run.

use std::fmt;
use std::process::Command;
use std::time::{Duration, Instant};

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

fn docker(args: &[&str]) -> Result<String, String> {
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

fn random_password() -> std::io::Result<String> {
    use std::io::Read;
    let mut raw = [0u8; 12];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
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
        pg.wait_ready(Duration::from_secs(60))?;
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

/// Start a `TestPg`, or explain why not. With `MELT_REQUIRE_DOCKER` set, unavailability is a panic
/// so CI cannot pass by skipping.
pub fn start_or_skip() -> Option<TestPg> {
    match TestPg::start() {
        Ok(pg) => Some(pg),
        Err(StartError::Unavailable(m)) if std::env::var_os("MELT_REQUIRE_DOCKER").is_none() => {
            eprintln!("SKIPPED: {m}");
            None
        }
        Err(e) => panic!("{e}"),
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
