//! Integration tests for [`PgBackup`].
//!
//! Each test gets its own seeded database from melt testpg ([`sf_db::testdb`]), so the master
//! seed provides `substrate.backups`. They never skip.

use std::time::SystemTime;

use sf_db::backup::{BackupEvent, BackupOutcome, PgBackup, SubstrateBackup};
use sf_db::testdb;

/// Round-trip: record a `BackupEvent` and verify `latest()` returns it.
#[tokio::test]
async fn record_and_latest_round_trip() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let backup = PgBackup::new(pool.clone(), "/tmp/sf-backups-test");

    let event = BackupEvent {
        completed_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_000),
        location: "gs://sf-backups-test/2026-06-01/base.tar.gz".to_string(),
        outcome: BackupOutcome::Success,
        start_lsn: Some("0/1A000000".to_string()),
    };

    backup
        .record(event.clone())
        .await
        .expect("record should succeed");

    let latest = backup
        .latest()
        .await
        .expect("latest should succeed")
        .expect("latest should return Some after record");

    assert_eq!(latest.location, event.location);
    assert_eq!(latest.outcome, BackupOutcome::Success);
    assert_eq!(latest.start_lsn, event.start_lsn);
}

/// Verify that a failure outcome round-trips correctly.
#[tokio::test]
async fn failure_outcome_round_trips() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let backup = PgBackup::new(pool.clone(), "/tmp/sf-backups-test");

    let event = BackupEvent {
        completed_at: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_750_000_100),
        location: "gs://sf-backups-test/2026-06-02/base.tar.gz".to_string(),
        outcome: BackupOutcome::Failure("disk full".to_string()),
        start_lsn: None,
    };

    backup
        .record(event.clone())
        .await
        .expect("record should succeed");

    let latest = backup
        .latest()
        .await
        .expect("latest should succeed")
        .expect("latest should return Some");

    assert_eq!(
        latest.outcome,
        BackupOutcome::Failure("disk full".to_string())
    );
    assert!(latest.start_lsn.is_none());
}

/// `latest()` returns `None` when no backups have been recorded.
#[tokio::test]
async fn latest_returns_none_when_empty() {
    let db = testdb::seeded();
    let pool = db.pool().await;

    let backup = PgBackup::new(pool.clone(), "/tmp/sf-backups-test");
    let latest = backup
        .latest()
        .await
        .expect("latest should succeed on empty table");
    assert!(latest.is_none(), "expected None for empty table");
}
