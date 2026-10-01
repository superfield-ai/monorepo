//! Shared helpers for the schema tests: a throwaway pgvector Postgres in a Docker container.
//!
//! The master seed creates the `vector` extension, so a test host needs pgvector. A host without it
//! can still run these tests, because the container carries it. A missing Docker image or daemon
//! returns `None` and the caller skips with a message, the same as a missing `initdb`.
#![allow(dead_code)]

use std::process::Command;
use std::time::{Duration, Instant};

pub const IMAGE: &str = "pgvector/pgvector:pg16";

pub struct DockerPg {
    id: String,
    pub port: u16,
}

fn docker(args: &[&str]) -> Option<String> {
    let out = Command::new("docker").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

impl DockerPg {
    /// Start a loopback-only, trust-auth Postgres with a `superfield` user and database.
    pub fn start() -> Option<DockerPg> {
        docker(&["image", "inspect", IMAGE])?;
        let id = docker(&[
            "run",
            "-d",
            "--rm",
            "--label",
            "sf-db-test=1",
            "-p",
            "127.0.0.1::5432",
            "-e",
            "POSTGRES_HOST_AUTH_METHOD=trust",
            "-e",
            "POSTGRES_USER=superfield",
            "-e",
            "POSTGRES_DB=superfield",
            IMAGE,
        ])?;
        let mapping = docker(&["port", &id, "5432/tcp"])?;
        let port: u16 = mapping.rsplit(':').next()?.parse().ok()?;
        let pg = DockerPg { id, port };
        // The entrypoint runs a temporary server first. Only the final server answers over TCP.
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            let ok = docker(&[
                "exec",
                &pg.id,
                "psql",
                "-h",
                "127.0.0.1",
                "-U",
                "superfield",
                "-d",
                "superfield",
                "-tAc",
                "select 1",
            ]);
            if ok.as_deref() == Some("1") {
                return Some(pg);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        None
    }

    pub fn url(&self, database: &str) -> String {
        format!("postgres://superfield@127.0.0.1:{}/{database}", self.port)
    }
}

impl Drop for DockerPg {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.id]);
    }
}
