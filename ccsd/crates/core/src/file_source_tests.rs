//! File source tests, against real temporary files and real renames,
//! truncations, unlinks and chmods. The writer below is a fixture. Nothing
//! here shows how a real agent rotates its log: it shows what this adapter
//! does for each filesystem event, one at a time.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use super::*;

const ID: &str = "agent-log";

struct Log {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Log {
    fn new() -> Log {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.log");
        Log { _dir: dir, path }
    }

    fn other(&self, name: &str) -> PathBuf {
        self.path.with_file_name(name)
    }

    fn append(&self, text: &[u8]) {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap();
        f.write_all(text).unwrap();
        f.sync_all().unwrap();
    }

    /// Rename rotation: the old file moves, the path is empty until the next
    /// append.
    fn rename_away(&self, to: &str) {
        fs::rename(&self.path, self.other(to)).unwrap();
    }

    /// Copytruncate: the same inode cut to nothing.
    fn truncate(&self) {
        let f = fs::OpenOptions::new().write(true).open(&self.path).unwrap();
        f.set_len(0).unwrap();
    }

    fn source(&self) -> FileSource {
        FileSource::new(ID, &self.path, 1_000, 1 << 20)
    }
}

fn receipt_for(b: &Batch, durable: bool) -> Receipt {
    Receipt {
        through: b.through,
        generation: b.generation,
        scan_digest: b.scan_digest,
        detector_version: ccsd_scanner::DETECTOR_VERSION,
        incidents: 0,
        incidents_durable: durable,
        gaps_acknowledged: b.gaps.iter().map(|g| g.seq).collect(),
    }
}

fn take(src: &mut FileSource) -> Batch {
    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    src.ack(&receipt_for(&b, true)).unwrap();
    b
}

#[test]
fn identity_is_dev_and_inode_and_a_renamed_file_is_drained_before_the_new_one() {
    let log = Log::new();
    log.append(b"old-1\n");
    let mut src = log.source();
    let start = src.open(None).unwrap();
    assert_eq!(start.at.offset, 0);
    let (dev, ino) = src.identity().unwrap();
    let md = fs::metadata(&log.path).unwrap();
    assert_eq!((dev, ino), (md.dev(), md.ino()));

    log.rename_away("agent.log.1");
    // The old writer still holds the renamed file and appends to it.
    fs::OpenOptions::new()
        .append(true)
        .open(log.other("agent.log.1"))
        .unwrap()
        .write_all(b"old-2\n")
        .unwrap();
    log.append(b"new-1\n");

    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.range_bytes(), b"old-1\nold-2\nnew-1\n");
    assert_eq!(b.layout.len(), 2, "two files, two segments");
    assert!(b.layout[0].0 < b.layout[1].0);
    assert!(b.gaps.is_empty(), "a rename loses nothing");
    assert_eq!(b.generation, start.generation);
    assert_ne!(src.identity().unwrap(), (dev, ino));
    src.ack(&receipt_for(&b, true)).unwrap();
    assert_eq!(src.extents.len(), 1, "the drained descriptor is closed");
}

#[test]
fn a_secret_split_across_a_rotation_is_whole_in_the_next_overlap() {
    let log = Log::new();
    log.append(b"first line\nkey=SYNTHETIC-STATIC-");
    let mut src = log.source();
    src.open(None).unwrap();
    take(&mut src);
    log.rename_away("agent.log.1");
    log.append(b"KEY-7f3a91c2\n");
    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.range_bytes(), b"KEY-7f3a91c2\n");
    let text = String::from_utf8_lossy(&b.bytes).to_string();
    assert!(text.contains("SYNTHETIC-STATIC-KEY-7f3a91c2"), "{text}");
    // The overlap maps to its real, earlier position.
    assert_eq!(b.position_of(0).segment, 1);
    assert_eq!(b.position_of(b.overlap).segment, 2);
}

#[test]
fn copytruncate_opens_a_new_generation_with_a_gap_the_cursor_cannot_pass() {
    let log = Log::new();
    log.append(&[b'a'; 100]);
    let mut src = log.source();
    let g0 = src.open(None).unwrap().generation;
    take(&mut src);
    // Served but not acknowledged, then lost to the cut.
    log.append(&[b'b'; 40]);
    assert_eq!(
        src.read_batch(MAX_BATCH_BYTES).unwrap().range_bytes().len(),
        40
    );
    log.truncate();
    log.append(b"after-cut\n");

    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.gaps.len(), 1);
    assert_eq!(b.gaps[0].kind, GapKind::Truncated);
    assert_eq!(b.gaps[0].bytes_lost, 40);
    assert_eq!(b.generation, g0 + 1);
    assert_eq!(b.range_bytes(), b"after-cut\n");
    assert_eq!(b.overlap, 0, "nothing before the cut is the cut's overlap");
    assert!(matches!(src.health(1_000), SourceHealth::Gap { gaps: 1 }));

    let mut r = receipt_for(&b, true);
    r.gaps_acknowledged.clear();
    assert_eq!(src.ack(&r).err(), Some(SourceFault::GapNotAcknowledged));
    assert_eq!(
        src.cursor, b.from,
        "the cursor stays before the gap's bytes"
    );
    src.ack(&receipt_for(&b, true)).unwrap();
    assert!(src.health(1_000).is_healthy());
}

#[test]
fn a_truncation_refilled_past_the_cursor_is_still_a_gap() {
    let log = Log::new();
    log.append(&[b'a'; 100]);
    let mut src = log.source();
    src.open(None).unwrap();
    take(&mut src);
    log.truncate();
    log.append(&[b'z'; 160]);
    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.gaps.len(), 1, "longer than before is not an append");
    assert_eq!(
        b.range_bytes(),
        &[b'z'; 160][..],
        "every new byte is served"
    );
}

#[test]
fn defeat_run_without_the_gap_check_a_copytruncate_is_lost_silently() {
    // The same event as the refilled-truncation test, with the check off.
    let log = Log::new();
    log.append(&[b'a'; 100]);
    let mut src = log.source();
    src.open(None).unwrap();
    take(&mut src);
    src.set_defeat(Defeat::SkipFileGapCheck);
    log.truncate();
    log.append(&[b'z'; 160]);
    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    // The first 100 new bytes were never served and nothing says so.
    assert!(b.gaps.is_empty());
    assert_eq!(b.range_bytes().len(), 60);
    assert!(src.gaps().is_empty());
}

#[test]
fn an_unlinked_file_is_drained_and_then_a_named_fault_that_keeps_the_cursor() {
    let log = Log::new();
    log.append(b"one\n");
    let mut src = log.source();
    src.open(None).unwrap();
    take(&mut src);
    log.append(b"two\n");
    fs::remove_file(&log.path).unwrap();
    assert_eq!(
        src.health(1_000),
        SourceHealth::Unavailable {
            reason: SourceFault::SourceMissing
        }
    );
    // The held descriptor still has the unread bytes.
    let b = take(&mut src);
    assert_eq!(b.range_bytes(), b"two\n");
    let at = src.cursor;
    assert_eq!(
        src.read_batch(MAX_BATCH_BYTES).err(),
        Some(SourceFault::SourceMissing)
    );
    assert_eq!(src.cursor, at);
    // A new file at the path is another identity: the next segment.
    log.append(b"three\n");
    let b = take(&mut src);
    assert_eq!(b.range_bytes(), b"three\n");
    assert!(b.gaps.is_empty());
}

#[test]
fn losing_read_permission_is_a_named_fault_and_the_cursor_stays() {
    let log = Log::new();
    log.append(b"one\n");
    let mut src = log.source();
    src.open(None).unwrap();
    take(&mut src);
    log.append(b"two\n");
    fs::set_permissions(&log.path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&log.path).is_ok() {
        return; // running with privileges that ignore mode bits
    }
    let at = src.cursor;
    assert_eq!(
        src.read_batch(MAX_BATCH_BYTES).err(),
        Some(SourceFault::PermissionLost)
    );
    assert_eq!(src.cursor, at);
    assert_eq!(
        src.health(1_000),
        SourceHealth::Unavailable {
            reason: SourceFault::PermissionLost
        }
    );
    // A rotated-in file the monitor cannot read is the same fault.
    fs::set_permissions(&log.path, fs::Permissions::from_mode(0o600)).unwrap();
    log.rename_away("agent.log.1");
    log.append(b"new\n");
    fs::set_permissions(&log.path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        src.read_batch(MAX_BATCH_BYTES).err(),
        Some(SourceFault::PermissionLost)
    );
    fs::set_permissions(&log.path, fs::Permissions::from_mode(0o600)).unwrap();
    let b = take(&mut src);
    assert_eq!(b.range_bytes(), b"two\nnew\n", "nothing was skipped");
}

#[test]
fn overflow_of_undrained_rotations_is_a_recorded_loss_and_a_full_backlog_is_stale() {
    let log = Log::new();
    log.append(b"f1\n");
    let mut src = log.source();
    src.set_max_draining(1);
    src.open(None).unwrap();
    // Three rotations, read between each, never acknowledged.
    for (i, name) in ["agent.log.1", "agent.log.2", "agent.log.3"]
        .iter()
        .enumerate()
    {
        log.rename_away(name);
        log.append(format!("f{}\n", i + 2).as_bytes());
        src.read_batch(MAX_BATCH_BYTES).unwrap();
    }
    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert!(b.gaps.iter().any(|g| g.kind == GapKind::SegmentLost));
    assert!(matches!(src.health(1_000), SourceHealth::Gap { .. }));
    src.ack(&receipt_for(&b, true)).unwrap();

    let log = Log::new();
    log.append(&[b'x'; 2048]);
    let mut small = FileSource::new(ID, &log.path, 1_000, 1024);
    small.open(None).unwrap();
    assert!(matches!(small.health(1_000), SourceHealth::Stale { .. }));
}

#[test]
fn batches_keep_the_shared_contract() {
    let log = Log::new();
    let line: Vec<u8> = (0..4096u32).map(|i| b'a' + (i % 26) as u8).collect();
    let mut all = Vec::new();
    for _ in 0..(3 * 1024 * 1024 / 4096) {
        all.extend_from_slice(&line);
    }
    log.append(&all);
    let mut src = log.source();
    src.open(None).unwrap();

    let b1 = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert!(
        b1.bytes.len() as u64 <= MAX_BATCH_BYTES,
        "inside the scanner's cut"
    );
    assert_eq!(
        b1.range_bytes().len() as u64,
        MAX_BATCH_BYTES - OVERLAP_BYTES
    );
    assert_eq!(
        b1.scan_digest,
        <[u8; 32]>::from(Sha256::digest(b1.range_bytes()))
    );

    // Receipt checks, as for the spool.
    let mut wrong = receipt_for(&b1, true);
    wrong.scan_digest = [0; 32];
    assert_eq!(src.ack(&wrong).err(), Some(SourceFault::ScanNotOfRawBytes));
    assert_eq!(
        src.ack(&receipt_for(&b1, false)).err(),
        Some(SourceFault::IncidentsNotDurable)
    );
    let mut stale = receipt_for(&b1, true);
    stale.generation += 1;
    assert_eq!(src.ack(&stale).err(), Some(SourceFault::StaleGeneration));
    assert_eq!(src.cursor, b1.from);
    // An unacknowledged batch is served again, byte for byte.
    let again = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(again.bytes, b1.bytes);
    let ok = receipt_for(&again, true);
    src.ack(&ok).unwrap();
    assert!(src.ack(&ok).unwrap().replayed);

    let b2 = src.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b2.overlap as u64, OVERLAP_BYTES);
    assert_eq!(
        &b2.bytes[..b2.overlap],
        &b1.range_bytes()[b1.range_bytes().len() - b2.overlap..]
    );
    assert_eq!(
        b2.scan_digest,
        <[u8; 32]>::from(Sha256::digest(b2.range_bytes()))
    );
}

#[test]
fn nothing_is_acknowledged_that_was_not_served() {
    let log = Log::new();
    log.append(b"x\n");
    let mut src = log.source();
    src.open(None).unwrap();
    let b = src.read_batch(MAX_BATCH_BYTES).unwrap();
    src.close();
    assert_eq!(
        src.ack(&receipt_for(&b, true)).err(),
        Some(SourceFault::Closed)
    );
    src.open(None).unwrap();
    assert_eq!(
        src.ack(&receipt_for(&b, true)).err(),
        Some(SourceFault::NothingServed)
    );
}

#[test]
fn a_restart_resumes_from_the_cursor_and_a_shorter_file_is_a_restart_gap() {
    let log = Log::new();
    log.append(b"abcdefghij");
    let mut src = log.source();
    src.open(None).unwrap();
    let b = take(&mut src);
    let cursor = Cursor {
        source: ID.to_string(),
        generation: b.generation,
        at: b.through,
    };
    log.append(b"klm");
    let mut again = log.source();
    let at = again.open(Some(&cursor)).unwrap();
    assert_eq!(at.at, cursor.at);
    let b = again.read_batch(MAX_BATCH_BYTES).unwrap();
    assert_eq!(b.range_bytes(), b"klm");
    assert_eq!(
        &b.bytes[..b.overlap],
        b"abcdefghij",
        "overlap is re-read from the file"
    );

    log.truncate();
    log.append(b"xy");
    let mut shorter = log.source();
    shorter.open(Some(&cursor)).unwrap();
    assert_eq!(shorter.gaps().len(), 1);
    assert_eq!(shorter.gaps()[0].kind, GapKind::Restart);
    assert_eq!(shorter.gaps()[0].bytes_lost, 8);

    let missing = Log::new();
    assert_eq!(
        missing.source().open(None).err(),
        Some(SourceFault::SourceMissing)
    );
}
