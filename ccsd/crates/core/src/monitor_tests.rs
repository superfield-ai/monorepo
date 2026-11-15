//! Monitor tests, against real files in a temporary directory and an
//! in-process runtime.
//!
//! Honest scope: the spool writer below is a fixture, not a product. Every
//! segment file, the journal, the latch and the audit chain are real files
//! written through real `fsync`, and every secret is a synthetic marker
//! string. Passing here shows the source adapter, the detector wiring, the
//! durable incident and cursor order, the attributable denial, the freeze, the
//! health gates and their refusals behave against these fixtures. It shows
//! nothing about a real workload, a real runtime's capture, a wire message, a
//! real provider, or a power cut. The crash and multi-process cases are in
//! `tests/container_log_monitor.rs`.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ccsd_scanner::{Detector, EntropyRule, Fingerprints};
use zeroize::Zeroizing;

use super::*;
use crate::log_source::{
    Cursor, GapKind, LogSource, Receipt, SourceFault, SourceHealth, SpoolSource,
    PUBLIC_SEGMENT_BASE,
};
use crate::monitor::Monitor;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, RuleKind, SourceMode};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const MONITOR: u32 = 4000;
const READER: u32 = 5000;
const SOURCE: &str = "workload-log";
const OPTIONAL: &str = "optional-log";
const SECRET: &str = "SYNTHETIC-STATIC-KEY-7f3a91c2d4e6b8a05c1f-do-not-leak";
const KEY: [u8; 32] = [0x5a; 32];
/// Leases and sessions share one ID space in this subset, so the lease a
/// fingerprint names is also the session the denial closes.
const LEASE: [u8; 16] = [0x21; 16];

// ---- the fixtures -----------------------------------------------------------

/// A capture spool, written the way chapter 8's capture writes one: `0600`
/// segment files named `s{number:020}.log` under a `0700` directory. A fixture:
/// the product reads this layout, it does not write it.
struct Spool {
    dir: PathBuf,
    segment: u64,
}

impl Spool {
    fn new(root: &Path, name: &str) -> Spool {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Spool { dir, segment: 1 }
    }

    fn path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("s{n:020}.log"))
    }

    fn public_path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("p{n:020}.log"))
    }

    fn write(&self, text: &str) {
        self.write_to(self.path(self.segment), text.as_bytes());
    }

    fn write_to(&self, path: PathBuf, bytes: &[u8]) {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        f.write_all(bytes).unwrap();
        f.sync_all().unwrap();
    }

    /// Rename rotation: the next segment number takes the new output.
    fn rotate(&mut self) {
        self.segment += 1;
    }

    /// Copytruncate rotation: the same name, cut back to nothing.
    fn truncate(&self) {
        let f = fs::OpenOptions::new()
            .write(true)
            .open(self.path(self.segment))
            .unwrap();
        f.set_len(0).unwrap();
        f.sync_all().unwrap();
    }

    /// The same segment number, a different file.
    fn replace(&self, text: &str) {
        let p = self.path(self.segment);
        fs::remove_file(&p).unwrap();
        self.write_to(p, text.as_bytes());
    }

    /// A redacted public segment, in the public stream's own number space.
    fn publish_redacted(&self, n: u64, text: &str) {
        self.write_to(self.public_path(PUBLIC_SEGMENT_BASE + n), text.as_bytes());
    }
}

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    mandatory: bool,
    /// Keeps every fixture session's nonce distinct.
    seq: AtomicU64,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        mandatory: true,
        seq: AtomicU64::new(0),
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(&self.dir.path().join("store"), STORE);
        fs::create_dir_all(&c.dir).unwrap();
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.monitors = BTreeSet::from([MONITOR]);
        if self.mandatory {
            c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
        }
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn spool(&self, name: &str) -> Spool {
        Spool::new(self.dir.path(), name)
    }
}

fn std_policy(epoch: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            ..Default::default()
        },
    )]);
    p.policy_epoch = epoch;
    p.sources.insert(OPTIONAL.to_string(), SourceMode::Optional);
    p.sources.insert(SOURCE.to_string(), SourceMode::Mandatory);
    p
}

fn stocked(e: &Env) -> Runtime {
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    rt
}

fn sess_req() -> policy::Request {
    let mut r = request();
    r.destination = None;
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r
}

fn detector() -> Detector {
    let mut fp = Fingerprints::new(KEY);
    let mut secret = Zeroizing::new(SECRET.as_bytes().to_vec());
    fp.register(LEASE, &mut secret).unwrap();
    Detector::new(fp)
}

fn guessing_detector() -> Detector {
    let fp = Fingerprints::new(KEY);
    Detector::new(fp)
        .with_vendor_patterns()
        .with_entropy(EntropyRule::default())
}

fn source(e: &Env, s: &Spool) -> SpoolSource {
    SpoolSource::open_dir(SOURCE, &s.dir, e.now(), 1 << 20).unwrap()
}

/// Prepares and binds a session whose id is not `LEASE`: the lease a leak
/// names is separate from the session the test authorizes, except where a
/// test needs them to be the same object.
fn bound(e: &Env, rt: &Runtime, n: u8) -> [u8; 16] {
    let ids = SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    };
    let id = rt.prepare_session(APP, ids, sess_req()).unwrap();
    rt.bind_session(
        APP,
        id,
        Evidence {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            service_id: [n; 16],
            digest: [n + 7; 32],
            observed_at: e.now(),
        },
    )
    .unwrap();
    id
}

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

/// Reads every byte of the store directory and the spool, so a test can assert
/// no credential is anywhere in it.
fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(p) = todo.pop() {
        let Ok(rd) = fs::read_dir(&p) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                todo.push(path);
            } else if let Ok(b) = fs::read(&path) {
                out.extend_from_slice(&b);
            }
        }
    }
    out
}

// ---- the privileged source --------------------------------------------------

#[test]
fn a_spool_anyone_can_read_is_not_a_privileged_source() {
    let e = env();
    let s = e.spool("raw");
    s.write("hello\n");
    // A group- or world-readable directory is refused outright.
    fs::set_permissions(&s.dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        SpoolSource::open_dir(SOURCE, &s.dir, e.now(), 1 << 20).err(),
        Some(SourceFault::NotPrivileged)
    );
    fs::set_permissions(&s.dir, fs::Permissions::from_mode(0o700)).unwrap();
    // So is a segment file anyone can read.
    fs::set_permissions(s.path(1), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        SpoolSource::open_dir(SOURCE, &s.dir, e.now(), 1 << 20).err(),
        Some(SourceFault::NotPrivileged)
    );
}

#[test]
fn the_redacted_public_stream_is_refused_by_name() {
    let e = env();
    let s = e.spool("raw");
    s.publish_redacted(1, "key=[redacted]\n");
    assert_eq!(
        SpoolSource::open_dir(SOURCE, &s.dir, e.now(), 1 << 20).err(),
        Some(SourceFault::RedactedStream),
        "a public segment in the directory refuses the whole source"
    );
}

#[test]
fn a_public_offset_can_never_address_the_raw_stream() {
    let e = env();
    let s = e.spool("raw");
    s.write("one\n");
    let mut src = source(&e, &s);
    let public = Cursor {
        source: SOURCE.to_string(),
        generation: 0,
        at: Position {
            segment: PUBLIC_SEGMENT_BASE + 1,
            offset: 0,
        },
    };
    assert_eq!(
        src.open(Some(&public)).err(),
        Some(SourceFault::ForeignOffsetSpace)
    );
    src.open(None).unwrap();
    let b = src.read_batch(1 << 20).unwrap();
    let mut r = receipt_for(&b, true);
    r.through.segment = PUBLIC_SEGMENT_BASE + 1;
    assert_eq!(src.ack(&r).err(), Some(SourceFault::ForeignOffsetSpace));
}

fn receipt_for(b: &crate::log_source::Batch, durable: bool) -> Receipt {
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

#[test]
fn an_acknowledgment_must_be_earned() {
    let e = env();
    let s = e.spool("raw");
    s.write("one two three\n");
    let mut src = source(&e, &s);
    src.open(None).unwrap();
    let b = src.read_batch(1 << 20).unwrap();
    assert_eq!(
        b.from,
        Position {
            segment: 1,
            offset: 0
        }
    );
    assert_eq!(
        b.through,
        Position {
            segment: 1,
            offset: 14
        }
    );

    // A receipt over other bytes -- redacted output, a replay, another
    // position -- is refused and the cursor does not move.
    let mut wrong = receipt_for(&b, true);
    wrong.scan_digest = [0; 32];
    assert_eq!(src.ack(&wrong).err(), Some(SourceFault::ScanNotOfRawBytes));
    // Acknowledging before the incidents are durable is refused.
    let early = receipt_for(&b, false);
    assert_eq!(
        src.ack(&early).err(),
        Some(SourceFault::IncidentsNotDurable)
    );
    // The same range is served again, unchanged.
    let again = src.read_batch(1 << 20).unwrap();
    assert_eq!((again.from, again.through), (b.from, b.through));
    // An earned receipt moves it, and a lost reply is answered from the record.
    let good = receipt_for(&b, true);
    assert!(
        !src.ack(&good).unwrap().replayed,
        "the first one is the real one"
    );
    assert!(
        src.ack(&good).unwrap().replayed,
        "a lost reply is answered from the record"
    );
    let empty = src.read_batch(1 << 20).unwrap();
    assert_eq!(empty.from, b.through);
    assert!(empty.end_of_stream);
}

#[test]
fn a_recorded_loss_must_be_named_before_the_cursor_passes_it() {
    let e = env();
    let s = e.spool("raw");
    s.write("first line\n");
    let mut src = source(&e, &s);
    src.open(None).unwrap();
    let b = src.read_batch(1 << 20).unwrap();
    src.ack(&receipt_for(&b, true)).unwrap();
    // A copytruncate: the same name, cut back, then more output. The cut is
    // noticed by the bytes behind the cursor changing, not only by the file
    // getting shorter, so a refill past the old length is caught too.
    s.truncate();
    s.write("after the cut\n");
    let b = src.read_batch(1 << 20).unwrap();
    assert_eq!(b.gaps.len(), 1, "{:?}", b.gaps);
    assert_eq!(b.gaps[0].kind, GapKind::Truncated);
    assert!(b.generation > 0, "a truncation opens a new generation");
    let mut silent = receipt_for(&b, true);
    silent.gaps_acknowledged.clear();
    assert_eq!(
        src.ack(&silent).err(),
        Some(SourceFault::GapNotAcknowledged)
    );
    src.ack(&receipt_for(&b, true)).unwrap();
}

#[test]
fn rename_rotation_is_followed_and_a_replaced_file_is_a_new_generation() {
    let e = env();
    let mut s = e.spool("raw");
    s.write("alpha\n");
    let mut src = source(&e, &s);
    src.open(None).unwrap();
    let b = src.read_batch(1 << 20).unwrap();
    src.ack(&receipt_for(&b, true)).unwrap();
    // Rename rotation: the old descriptor drains, the new file continues.
    s.rotate();
    s.write("beta\n");
    let b = src.read_batch(1 << 20).unwrap();
    assert_eq!(b.range_bytes(), b"beta\n");
    assert_eq!(b.gaps, vec![], "a clean rotation loses nothing");
    assert_eq!(b.through.segment, 2, "the range spans the rotation");
    src.ack(&receipt_for(&b, true)).unwrap();
    // The same segment number, different content: a loss, and a generation.
    // Whether it is seen as a changed identity or as a truncation depends on
    // whether the filesystem handed the new file the old inode, so the test
    // asserts the loss and not which of the two names it got.
    let was = src.generation();
    s.replace("gamma\n");
    let b = src.read_batch(1 << 20).unwrap();
    assert!(!b.gaps.is_empty(), "a replaced segment is a recorded loss");
    assert!(b
        .gaps
        .iter()
        .all(|g| matches!(g.kind, GapKind::IdentityChanged | GapKind::Truncated)));
    assert!(b.generation > was);
}

#[test]
fn the_batch_carries_the_declared_overlap_across_a_chunk_boundary() {
    let e = env();
    let s = e.spool("raw");
    let (head, tail) = SECRET.split_at(20);
    s.write(&format!("key={head}"));
    let mut src = source(&e, &s);
    src.open(None).unwrap();
    let d = detector();
    let b = src.read_batch(1 << 20).unwrap();
    assert_eq!(
        d.scan(&b.bytes).findings,
        vec![],
        "a fragment matches nothing"
    );
    src.ack(&receipt_for(&b, true)).unwrap();
    s.write(&format!("{tail} done\n"));
    let b = src.read_batch(1 << 20).unwrap();
    assert!(b.overlap > 0, "the overlap carries the already-read bytes");
    let scan = d.scan(&b.bytes);
    assert_eq!(scan.attributable().count(), 1, "{scan:?}");
    // The hit maps back to where it really is: before this batch's start.
    let at = b.position_of(scan.findings[0].at as usize);
    assert_eq!(
        at,
        Position {
            segment: 1,
            offset: 4
        }
    );
    assert!(at < b.from);
}

#[test]
fn a_secret_in_the_last_overlap_of_a_full_batch_is_found() {
    let e = env();
    let s = e.spool("raw");
    let line = "2026-11-14 info: request served ok\n".to_string();
    // The secret sits inside the last OVERLAP_BYTES of the second full window.
    let lead = (2 << 20) - 200;
    let mut text = line.repeat(lead / line.len());
    text.push_str(&format!("key={SECRET} done\n"));
    text.push_str(&line.repeat(200));
    s.write(&text);
    let mut src = source(&e, &s);
    src.open(None).unwrap();
    let d = detector();
    let mut found = 0;
    for _ in 0..8 {
        let b = src.read_batch(1 << 20).unwrap();
        assert!(
            b.bytes.len() <= ccsd_scanner::MAX_BATCH_BYTES,
            "a batch never exceeds what the scanner reads"
        );
        let scan = d.scan(&b.bytes);
        assert!(scan.incomplete.is_empty(), "{:?}", scan.incomplete);
        found += scan.attributable().count();
        src.ack(&receipt_for(&b, true)).unwrap();
        if b.end_of_stream {
            break;
        }
    }
    assert!(found >= 1, "the secret in the unscanned tail was lost");
}

// ---- the durable order ------------------------------------------------------

fn incident(at_offset: u64, lease: Option<[u8; 16]>) -> Incident {
    Incident {
        source: SOURCE.to_string(),
        generation: 0,
        at: Position {
            segment: 1,
            offset: at_offset,
        },
        length: SECRET.len() as u64,
        fingerprint: [7; 32],
        lease,
        detector_version: ccsd_scanner::DETECTOR_VERSION,
    }
}

#[test]
fn a_cursor_cannot_pass_an_incident_that_is_not_durable() {
    let e = env();
    let rt = stocked(&e);
    let cursor = CursorRecord {
        source: SOURCE.to_string(),
        generation: 0,
        at: Position {
            segment: 1,
            offset: 200,
        },
        incidents: 1,
    };
    let i = incident(4, Some(LEASE));
    // This is the check the defeat run removes.
    assert_eq!(
        rt.acknowledge_cursor(MONITOR, &cursor, std::slice::from_ref(&i)),
        Err(Refusal::Monitor(MonitorFault::NotDurable))
    );
    assert_eq!(rt.monitor_cursor(MONITOR, SOURCE).unwrap(), None);
    rt.record_incidents(MONITOR, std::slice::from_ref(&i))
        .unwrap();
    rt.acknowledge_cursor(MONITOR, &cursor, std::slice::from_ref(&i))
        .unwrap();
    assert_eq!(
        rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap().at,
        cursor.at
    );
    // A cursor never goes backwards and never changes generation downwards.
    assert_eq!(
        rt.acknowledge_cursor(MONITOR, &cursor, &[]),
        Err(Refusal::Monitor(MonitorFault::CursorRegressed))
    );
    let mut old = cursor.clone();
    old.generation = 0;
    old.at.offset = 100;
    assert_eq!(
        rt.acknowledge_cursor(MONITOR, &old, &[]),
        Err(Refusal::Monitor(MonitorFault::CursorRegressed))
    );
}

#[test]
fn an_attributable_incident_denies_its_lease_and_keeps_provider_status_apart() {
    let e = env();
    let rt = stocked(&e);
    let out = rt
        .record_incidents(MONITOR, &[incident(4, Some(LEASE))])
        .unwrap();
    assert_eq!((out.stored, out.duplicates), (1, 0));
    assert_eq!(
        out.frozen,
        Vec::<String>::new(),
        "an attributed hit freezes nothing"
    );
    assert_eq!(
        out.denials,
        vec![(
            LEASE,
            DenialAck::Durable {
                journal_recorded: true
            }
        )]
    );
    let report = rt.incident_report(MONITOR).unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].lease, Some(LEASE));
    assert!(report[0].local_denied, "revoked locally");
    assert_eq!(
        report[0].provider,
        ProviderStatus::Unsupported,
        "nothing here observed a provider, so nothing claims it did"
    );
    // The rotation work item is local durable state.
    let work = rt.rotation_work(RESPONDER).unwrap();
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].lease, LEASE);
    assert!(work[0].local_denied);
    assert_eq!(work[0].provider, ProviderStatus::Unsupported);
    assert_eq!(work[0].sources, BTreeSet::from([SOURCE.to_string()]));
    // The denial survives a restart, which is ADR 0010's rule.
    rt.shutdown_clean().unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert!(rt.incident_report(MONITOR).unwrap()[0].local_denied);
    assert_eq!(rt.rotation_work(RESPONDER).unwrap().len(), 1);
}

#[test]
fn an_unattributed_incident_freezes_the_source_and_revokes_nothing() {
    let e = env();
    let rt = stocked(&e);
    let out = rt.record_incidents(MONITOR, &[incident(4, None)]).unwrap();
    assert_eq!(out.stored, 1);
    assert_eq!(out.denials, vec![], "a guess revokes nothing");
    assert_eq!(out.frozen, vec![SOURCE.to_string()]);
    assert_eq!(
        rt.frozen_sources().unwrap(),
        BTreeSet::from([SOURCE.to_string()])
    );
    assert_eq!(rt.rotation_work(RESPONDER).unwrap(), vec![]);
    // A freeze is not a pause: a healthy report does not lift it, and neither
    // does a restart.
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourceFrozen));
    rt.shutdown_clean().unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(
        rt.frozen_sources().unwrap(),
        BTreeSet::from([SOURCE.to_string()])
    );
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourceFrozen));
}

impl Runtime {
    /// The refusal a fresh activation gets, or `None` when it is allowed. A
    /// prepare that fails is a test bug, not an activation refusal: a prepared
    /// session is inactive and grants nothing, so the gate is on the bind.
    fn bind_refusal(&self, e: &Env) -> Option<Refusal> {
        let n = 90u8;
        let nonce = [e.seq.fetch_add(1, Ordering::SeqCst) as u8 + 1; 16];
        let ids = SessionIds {
            service_id: [n; 16],
            incarnation_id: [n + 100; 16],
            nonce,
            digest: [n + 7; 32],
            job_deadline: None,
        };
        let id = self
            .prepare_session(APP, ids, sess_req())
            .expect("prepare is not gated: an inactive session grants nothing");
        self.bind_session(
            APP,
            id,
            Evidence {
                incarnation_id: [n + 100; 16],
                nonce,
                service_id: [n; 16],
                digest: [n + 7; 32],
                observed_at: e.now(),
            },
        )
        .err()
    }
}

#[test]
fn an_incident_is_deduplicated_by_generation_offset_and_detector_version() {
    let e = env();
    let rt = stocked(&e);
    let i = incident(4, Some(LEASE));
    assert_eq!(
        rt.record_incidents(MONITOR, std::slice::from_ref(&i))
            .unwrap()
            .stored,
        1
    );
    let again = rt
        .record_incidents(MONITOR, std::slice::from_ref(&i))
        .unwrap();
    assert_eq!((again.stored, again.duplicates), (0, 1));
    assert_eq!(
        again.denials.len(),
        1,
        "a replayed scan asks for the same denial, which is already in force"
    );
    assert_eq!(rt.incident_report(MONITOR).unwrap().len(), 1);
    // Another generation, another offset or another detector version is
    // another incident, because the bytes are not the same bytes.
    let mut other = i.clone();
    other.generation = 1;
    assert_eq!(rt.record_incidents(MONITOR, &[other]).unwrap().stored, 1);
    let mut other = i.clone();
    other.at.offset = 5;
    assert_eq!(rt.record_incidents(MONITOR, &[other]).unwrap().stored, 1);
    let mut other = i;
    other.detector_version = ccsd_scanner::DETECTOR_VERSION + 1;
    assert_eq!(rt.record_incidents(MONITOR, &[other]).unwrap().stored, 1);
    assert_eq!(rt.incident_report(MONITOR).unwrap().len(), 4);
}

#[test]
fn only_a_configured_monitor_may_store_an_incident_or_move_a_cursor() {
    let e = env();
    let rt = stocked(&e);
    let i = incident(4, Some(LEASE));
    for uid in [APP, RESPONDER, ADMIN, READER] {
        assert_eq!(
            rt.record_incidents(uid, std::slice::from_ref(&i)),
            Err(Refusal::Unauthorized),
            "uid {uid} is not a configured monitor"
        );
        assert_eq!(rt.monitor_cursor(uid, SOURCE), Err(Refusal::Unauthorized));
    }
    // A monitor's authority is bounded to the lease its own incident names.
    // The general denial entry point stays responder-only.
    assert_eq!(
        rt.deny(MONITOR, Scope::Store),
        Err(Refusal::Unauthorized),
        "a monitor cannot deny the store"
    );
    assert_eq!(
        rt.deny(MONITOR, Scope::Lease(LEASE)),
        Err(Refusal::Unauthorized)
    );
    // An unregistered source is refused even for a monitor.
    let mut elsewhere = i;
    elsewhere.source = "not-registered".into();
    assert_eq!(
        rt.record_incidents(MONITOR, &[elsewhere]),
        Err(Refusal::Monitor(MonitorFault::UnknownSource))
    );
}

#[test]
fn the_incident_store_is_bounded_and_drops_nothing_to_make_room() {
    let e = env();
    let rt = stocked(&e);
    let batch: Vec<Incident> = (0..MAX_INCIDENTS as u64)
        .map(|n| incident(n, None))
        .collect();
    assert_eq!(
        rt.record_incidents(MONITOR, &batch).unwrap().stored,
        MAX_INCIDENTS
    );
    assert_eq!(
        rt.record_incidents(MONITOR, &[incident(MAX_INCIDENTS as u64 + 1, None)]),
        Err(Refusal::Monitor(MonitorFault::TooManyIncidents))
    );
    assert_eq!(rt.incident_report(MONITOR).unwrap().len(), MAX_INCIDENTS);
}

// ---- what a reader sees -----------------------------------------------------

#[test]
fn a_reader_that_is_not_a_monitor_sees_no_fingerprint() {
    let e = env();
    let rt = stocked(&e);
    rt.record_incidents(MONITOR, &[incident(4, Some(LEASE))])
        .unwrap();
    for uid in [MONITOR, RESPONDER] {
        assert!(
            rt.incident_report(uid).unwrap()[0].fingerprint.is_some(),
            "a monitor or a responder sees the fingerprint"
        );
    }
    for uid in [APP, READER, ADMIN] {
        let row = &rt.incident_report(uid).unwrap()[0];
        assert_eq!(
            row.fingerprint, None,
            "ADR 0006 restricts fingerprint material to the monitor"
        );
        // The position and the separate statuses are still reported.
        assert_eq!(row.lease, Some(LEASE));
        assert!(row.local_denied);
        assert_eq!(row.provider, ProviderStatus::Unsupported);
    }
    assert_eq!(rt.rotation_work(READER), Err(Refusal::Unauthorized));
}

#[test]
fn no_credential_byte_reaches_the_store_the_report_or_a_refusal() {
    let e = env();
    let rt = stocked(&e);
    let s = e.spool("raw");
    s.write(&format!("key={SECRET}\n"));
    let mut m = Monitor::new(&rt, detector(), source(&e, &s), MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.stored, 1);
    assert_eq!(pass.denied.len(), 1);
    m.close();
    // Every durable byte core owns, and every printable form of the report.
    let store = all_bytes(&e.dir.path().join("store"));
    let shown = format!(
        "{:?}{:?}{:?}",
        rt.incident_report(MONITOR).unwrap(),
        rt.rotation_work(RESPONDER).unwrap(),
        rt.monitor_gaps(MONITOR, SOURCE).unwrap()
    );
    for needle in [
        SECRET.as_bytes().to_vec(),
        SECRET.as_bytes()[..16].to_vec(),
        b"do-not-leak".to_vec(),
    ] {
        assert!(
            !store.windows(needle.len()).any(|w| w == needle.as_slice()),
            "the store holds a credential fragment"
        );
        assert!(
            !shown
                .as_bytes()
                .windows(needle.len())
                .any(|w| w == needle.as_slice()),
            "the report holds a credential fragment"
        );
    }
    assert!(rt.verify_audit().unwrap() > 0);
}

// ---- the health gates -------------------------------------------------------

#[test]
fn monitoring_loss_blocks_activation_and_credential_authorization() {
    let e = env();
    let rt = stocked(&e);
    // Never reported: nothing activates.
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
    let id = bound(&e, &rt, 3);
    assert!(rt.authorize_use(APP, id, live(&e, 3)).is_ok());
    // Monitoring lost: ongoing authorization stops too, and so does a new
    // activation.
    rt.report_source_health(MONITOR, SOURCE, false).unwrap();
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 3)),
        Err(Refusal::SourcePaused)
    );
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
    // The pause lifts by itself on the next healthy report. It is not a denial.
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert!(rt.authorize_use(APP, id, live(&e, 3)).is_ok());
    // A silent monitor does not hold the gate open.
    e.advance(crate::runtime::SOURCE_HEALTH_MAX_AGE_SECS + 1);
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 3)),
        Err(Refusal::SourcePaused)
    );
}

#[test]
fn a_full_spool_and_a_lagging_monitor_report_stale_not_healthy() {
    let e = env();
    let s = e.spool("raw");
    s.write(&"x".repeat(4096));
    // A held-byte limit below what the spool holds: the required-monitor
    // profile is behind, so the source is not healthy.
    let mut src = SpoolSource::open_dir(SOURCE, &s.dir, e.now(), 1024).unwrap();
    src.open(None).unwrap();
    assert!(matches!(
        src.health(e.now()),
        SourceHealth::Stale {
            lag_bytes: 4096,
            ..
        }
    ));
    let b = src.read_batch(1 << 20).unwrap();
    src.ack(&receipt_for(&b, true)).unwrap();
    src.note_progress(e.now());
    assert_eq!(src.health(e.now()), SourceHealth::Fresh { lag_bytes: 0 });
    // Output nobody acknowledged for longer than the threshold is also stale.
    s.write("more\n");
    e.advance(crate::log_source::MAX_LAG_SECS + 1);
    assert!(matches!(src.health(e.now()), SourceHealth::Stale { .. }));
    // An unacknowledged loss is its own unhealthy state: coverage has a hole.
    let mut src = SpoolSource::open_dir(SOURCE, &s.dir, e.now(), 1 << 20).unwrap();
    src.open(None).unwrap();
    s.truncate();
    let _ = src.read_batch(1 << 20).unwrap();
    assert!(matches!(src.health(e.now()), SourceHealth::Gap { gaps: 1 }));
}

#[test]
fn a_closed_or_vanished_source_is_unavailable_and_reports_unhealthy() {
    let e = env();
    let rt = stocked(&e);
    let s = e.spool("raw");
    s.write("one\n");
    let mut src = source(&e, &s);
    assert_eq!(
        src.health(e.now()),
        SourceHealth::Unavailable {
            reason: SourceFault::Closed
        }
    );
    src.open(None).unwrap();
    assert!(src.health(e.now()).is_healthy());
    let mut m = Monitor::new(&rt, detector(), src, MONITOR);
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    assert_eq!(rt.sources_healthy(), Ok(true));
    // The spool is gone.
    fs::remove_dir_all(&s.dir).unwrap();
    let h = m.report_health(e.now()).unwrap();
    assert_eq!(
        h,
        SourceHealth::Unavailable {
            reason: SourceFault::Unreadable
        }
    );
    assert_eq!(rt.sources_healthy(), Ok(false));
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
}

// ---- the loop ---------------------------------------------------------------

#[test]
fn the_monitor_scans_denies_and_advances_its_cursor_in_that_order() {
    let e = env();
    let rt = stocked(&e);
    let s = e.spool("raw");
    // The session that leaks is the lease the fingerprint names.
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    s.write("nothing interesting\n");
    let mut m = Monitor::new(&rt, detector(), source(&e, &s), MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!((pass.findings, pass.stored), (0, 0));
    assert_eq!(pass.acknowledged.unwrap().through.offset, 20);
    assert_eq!(
        rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap().at,
        Position {
            segment: 1,
            offset: 20
        }
    );
    // Now the workload prints the credential, base64 encoded, across a
    // rotation.
    let encoded = base64_of(SECRET);
    let (head, tail) = encoded.split_at(10);
    s.write(&format!("b64={head}"));
    m.source_mut().note_progress(e.now());
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.stored, 0, "a fragment is not a leak");
    s.write(&format!("{tail}\n"));
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.stored, 1, "{pass:?}");
    assert_eq!(pass.denied.len(), 1);
    assert_eq!(pass.denied[0].0, LEASE);
    assert!(matches!(pass.denied[0].1, DenialAck::Durable { .. }));
    assert!(pass.acknowledged.is_some());
    // The incident is at the real position, and the cursor is past it.
    let report = rt.incident_report(MONITOR).unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].at.segment, 1);
    let cursor = rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap();
    assert!(cursor.at > report[0].at);
}

fn base64_of(s: &str) -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = s.as_bytes();
    let mut out = String::new();
    for c in b.chunks(3) {
        let mut n = [0u8; 3];
        n[..c.len()].copy_from_slice(c);
        let v = u32::from(n[0]) << 16 | u32::from(n[1]) << 8 | u32::from(n[2]);
        for i in 0..4 {
            if i <= c.len() {
                out.push(SET[((v >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[test]
fn a_restarted_worker_resumes_from_cores_cursor_and_owns_none_of_its_own() {
    let e = env();
    let rt = stocked(&e);
    let s = e.spool("raw");
    s.write(&format!("key={SECRET}\n"));
    {
        let mut m = Monitor::new(&rt, detector(), source(&e, &s), MONITOR);
        m.open().unwrap();
        assert_eq!(m.poll(e.now()).unwrap().stored, 1);
    }
    // A brand new worker with no memory at all. It reads core's cursor and
    // finds nothing left to scan, so the incident is neither lost nor repeated.
    let mut m = Monitor::new(&rt, detector(), source(&e, &s), MONITOR);
    let at = m.open().unwrap();
    assert_eq!(
        at.at,
        rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap().at
    );
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(
        (pass.stored, pass.duplicates),
        (0, 0),
        "a hit wholly inside the already-acknowledged overlap is not stored again"
    );
    assert!(pass.end_of_stream);
    assert_eq!(rt.incident_report(MONITOR).unwrap().len(), 1);
}

#[test]
fn a_guessing_detector_freezes_and_a_frozen_source_blocks_activation() {
    let e = env();
    let rt = stocked(&e);
    let s = e.spool("raw");
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
    s.write("aws=AKIAIOSFODNN7EXAMPLE\n");
    let mut m = Monitor::new(&rt, guessing_detector(), source(&e, &s), MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.stored, 1);
    assert_eq!(pass.denied, vec![], "a vendor shape revokes nothing");
    assert_eq!(pass.frozen, vec![SOURCE.to_string()]);
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourceFrozen));
    assert_eq!(rt.incident_report(MONITOR).unwrap()[0].lease, None);
}

#[test]
fn an_optional_source_only_reports_degraded_health() {
    let mut e = env();
    e.mandatory = false;
    let rt = stocked(&e);
    // SOURCE is mandatory through policy; the optional one is not a gate.
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
    rt.report_source_health(MONITOR, OPTIONAL, false).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
    rt.report_source_health(MONITOR, SOURCE, false).unwrap();
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
}

#[path = "file_source_monitor_tests.rs"]
mod file_source;

#[path = "proxy_source_monitor_tests.rs"]
mod proxy_source;

#[path = "lag_backpressure_monitor_tests.rs"]
mod lag_backpressure;

#[path = "encoding_monitor_tests.rs"]
mod encoding;

#[path = "capture_source_monitor_tests.rs"]
mod capture_sources;
