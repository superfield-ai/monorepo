//! Integration tests for Postgres streaming replication and recovery drill.
//!
//! The primary is a pgvector cluster of the test's own from melt testpg. The hot standby is
//! built from it with `pg_basebackup -R` and started from the same pinned image's programs
//! ([`sf_db::testdb::server_programs`]), as a plain process of the test's user. No test skips.
//! `docker-compose.replication.yml` is the same topology for a developer who wants it by hand.
//!
//! # What is verified
//!
//! 1. **Write-to-primary → read-from-standby** — confirms WAL is being
//!    streamed and applied on the standby (replication lag check).
//! 2. **pg_basebackup args helper** — unit-level assertion that the helper
//!    returns the expected CLI argument vector.
//! 3. **WAL archive command template** — verifies the `cp %p <dir>/%f` form.
//! 4. **Recovery drill (backup round-trip)** — records a synthetic
//!    [`BackupEvent`] into `substrate.backups` on the primary and verifies
//!    `PgBackup::latest()` returns it correctly, simulating the event the
//!    CronJob runner would emit after `pg_basebackup` completes.
//!
//! See `docs/architecture.md` §Substrate Reliability for the full runbook
//! and `docker-compose.replication.yml` for the local stack definition.

use std::time::SystemTime;

use sf_db::backup::{
    pg_basebackup_args, wal_archive_command_template, BackupEvent, BackupOutcome,
    NoopSubstrateBackup, PgBackup, SubstrateBackup,
};
use sf_db::testdb;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A hot standby of `primary`: `pg_basebackup -R` into a directory of its own, then `postgres`
/// on it from the pinned image's programs. Dropping it stops the server and removes the directory.
struct Standby {
    server: std::process::Child,
    dir: std::path::PathBuf,
    port: u16,
    _programs: testdb::ServerPrograms,
}

impl Standby {
    fn start(primary: &testdb::Cluster) -> Standby {
        let programs = testdb::server_programs();
        let dir = std::env::temp_dir().join(format!("sf-standby-{}", uuid::Uuid::new_v4()));
        let data = dir.join("data");
        std::fs::create_dir_all(&dir).expect("standby dir");
        let out = std::process::Command::new(programs.bin_dir.join("pg_basebackup"))
            .envs(programs.env.iter().map(|(k, v)| (k, v)))
            .env("PGPASSWORD", primary.password())
            .arg("-D")
            .arg(&data)
            .args(["-h", primary.host(), "-p", &primary.port().to_string()])
            .args(["-U", primary.user(), "-R", "--wal-method=stream"])
            .output()
            .expect("run pg_basebackup");
        assert!(
            out.status.success(),
            "pg_basebackup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let listener = std::net::TcpListener::bind((primary.host(), 0)).expect("free port");
        let port = listener.local_addr().expect("port").port();
        drop(listener);
        let log = std::fs::File::create(dir.join("standby.log")).expect("standby log");
        let server = std::process::Command::new(programs.bin_dir.join("postgres"))
            .envs(programs.env.iter().map(|(k, v)| (k, v)))
            .arg("-D")
            .arg(&data)
            .args(["-c", &format!("port={port}")])
            .args(["-c", &format!("listen_addresses={}", primary.host())])
            .args(["-c", "unix_socket_directories="])
            .args(["-c", "hot_standby=on"])
            .args(["-c", "dynamic_shared_memory_type=mmap"])
            .args(["-c", "shared_buffers=32MB"])
            .stdout(log.try_clone().expect("log"))
            .stderr(log)
            .spawn()
            .expect("start the standby");
        Standby {
            server,
            dir,
            port,
            _programs: programs,
        }
    }

    /// A pool on the standby's `database`, once it accepts connections.
    async fn pool(&mut self, primary: &testdb::Cluster, database: &str) -> sqlx::PgPool {
        let url = format!(
            "postgres://{}:{}@{}:{}/{database}",
            primary.user(),
            primary.password(),
            primary.host(),
            self.port
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            match sqlx::PgPool::connect(&url).await {
                Ok(pool) => return pool,
                Err(e) => {
                    if let Ok(Some(status)) = self.server.try_wait() {
                        let log = std::fs::read_to_string(self.dir.join("standby.log"));
                        panic!("the standby exited ({status}): {}", log.unwrap_or_default());
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the standby never accepted a connection: {e}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    }
}

impl Drop for Standby {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Unit-level helper tests (no live DB required)
// ---------------------------------------------------------------------------

/// [`pg_basebackup_args`] returns the expected CLI argument vector.
#[test]
fn pg_basebackup_args_returns_correct_vector() {
    let args = pg_basebackup_args("/tmp/backup", "pg-primary", 5432);
    assert_eq!(
        args,
        vec![
            "-D",
            "/tmp/backup",
            "-h",
            "pg-primary",
            "-p",
            "5432",
            "-Ft",
            "-z",
            "--wal-method=stream",
        ]
    );
}

/// [`wal_archive_command_template`] returns the expected `cp` command.
#[test]
fn wal_archive_command_template_correct() {
    let cmd = wal_archive_command_template("/var/lib/postgresql/wal_archive");
    assert_eq!(cmd, "cp %p /var/lib/postgresql/wal_archive/%f");
}

/// [`NoopSubstrateBackup`] satisfies the trait with zero-cost stubs.
#[tokio::test]
async fn noop_backup_satisfies_seam() {
    let b = NoopSubstrateBackup;
    let event = BackupEvent {
        completed_at: SystemTime::now(),
        location: "gs://sf-backups-test/drill/base.tar.gz".to_string(),
        outcome: BackupOutcome::Success,
        start_lsn: Some("0/2000000".to_string()),
    };
    assert!(b.record(event).await.is_ok());
    assert!(b.latest().await.unwrap().is_none());
}

// ---------------------------------------------------------------------------
// Live-database tests
// ---------------------------------------------------------------------------

/// Recovery drill: record a [`BackupEvent`] via [`PgBackup`] on the primary
/// and verify `latest()` returns the correct event.
///
/// This simulates the CronJob runner calling `PgBackup::record` after
/// `pg_basebackup` completes.
#[tokio::test]
async fn recovery_drill_backup_event_round_trip() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let backup = PgBackup::new(pool.clone(), "/tmp/sf-recovery-drill");

    let event = BackupEvent {
        completed_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_750_100_000),
        location: "gs://sf-backups/dev/2026-06-05/base.tar.gz".to_string(),
        outcome: BackupOutcome::Success,
        start_lsn: Some("0/3A000000".to_string()),
    };

    backup
        .record(event.clone())
        .await
        .expect("record should succeed on primary");

    let latest = backup
        .latest()
        .await
        .expect("latest should succeed")
        .expect("latest should return Some after record");

    assert_eq!(latest.location, event.location);
    assert_eq!(latest.outcome, BackupOutcome::Success);
    assert_eq!(latest.start_lsn, event.start_lsn);
}

// ---------------------------------------------------------------------------
// Streaming replication: write to primary, read from standby
// ---------------------------------------------------------------------------

/// Confirms WAL is streamed: a table written on the primary becomes visible
/// on the hot standby within a short polling window.
#[tokio::test(flavor = "multi_thread")]
async fn write_primary_visible_on_standby() {
    let cluster = testdb::Cluster::start();
    let mut replica = Standby::start(&cluster);
    let database = cluster.maintenance_database();
    let primary = sqlx::PgPool::connect(&cluster.url(database))
        .await
        .expect("connect to the primary");
    let standby = replica.pool(&cluster, database).await;

    // Create a canary table on the primary.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS replication_canary (
            id   SERIAL PRIMARY KEY,
            val  TEXT NOT NULL,
            ts   TIMESTAMPTZ DEFAULT now()
        )
        "#,
    )
    .execute(&primary)
    .await
    .expect("create canary table on primary");

    // Insert a sentinel row.
    let sentinel = format!(
        "repl-drill-{}",
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    );

    sqlx::query("INSERT INTO replication_canary (val) VALUES ($1)")
        .bind(&sentinel)
        .execute(&primary)
        .await
        .expect("insert sentinel on primary");

    // Poll the standby for up to 30 seconds (≤ standby lag target).
    let mut found = false;
    for _ in 0..30 {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT val FROM replication_canary WHERE val = $1 LIMIT 1")
                .bind(&sentinel)
                .fetch_optional(&standby)
                .await
                .unwrap_or(None);

        if row.is_some() {
            found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    // Cleanup on primary — the DROP will also replicate.
    sqlx::query("DROP TABLE IF EXISTS replication_canary")
        .execute(&primary)
        .await
        .ok();

    assert!(
        found,
        "sentinel row written on primary was not visible on standby within 30 s; \
         check streaming replication health (pg_stat_replication)"
    );
}
