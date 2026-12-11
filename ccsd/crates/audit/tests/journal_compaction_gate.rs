//! Core compacts its journal only behind a receipt the verifier signs, and the
//! verifier signs a receipt for the current epoch only once every earlier epoch
//! is retained (ADR 0032, ADR 0024 "Journal compaction and sizing", feature
//! `ccsd-journal-compacts-and-warns-before-its-bound`).
//!
//! A real core runtime and the real verifier over a local sink. Core is
//! restarted once, so epoch 1 holds signed records that only core's journal
//! has. Core's journal bound is made small for the process.
//!
//! - `earlier_epoch_records_not_yet_retained_are_never_dropped`: with the gate,
//!   the verifier refuses the receipt for epoch 2 (`EarlierEpoch`), core's
//!   acknowledged sequence stays 0, core does not compact although the journal
//!   is past the compaction share, and every epoch 1 record is still in core's
//!   journal. After epoch 1 is shipped the receipt is signed, core compacts,
//!   and epoch 1 is retained in the sink in full and verifies.
//! - `defeat_run_without_the_epoch_gate_unshipped_records_are_dropped`: the
//!   same run with a verifier that was never told core's epochs (no ADR 0032
//!   gate). It signs the receipt for epoch 2, core compacts, and epoch 1's
//!   signed records are in neither core's journal nor the sink.
//!
//! Core runs on a test clock that stands still. Core denies new grants once
//! 60 s pass with no receipt (ADR 0011), and these tests ship nothing until
//! setup ends. A debug build writing 330 sessions on a loaded host took longer
//! than that on the wall clock, so core refused with `AuditDeadline` before the
//! gate was ever asked. The deadline is not what these tests prove.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use ccsd_audit::sink::{AuditSink, LocalSink, StreamId};
use ccsd_audit::verifier::{object_bytes, EpochInfo, Refusal, Verifier};
use ccsd_core::audit::AuditRecord;
use ccsd_core::journal::{replay_readonly, set_test_bounds};
use ccsd_core::platform::Profile;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Request, Rule, RuleKind, Selectors,
};
use ccsd_core::receipt::{PinnedKey, ReceiptIssuer, Trust};
use ccsd_core::runtime::{Config, ReceiptSetup, Runtime, SessionIds};

const STORE: [u8; 16] = [9; 16];
const ADMIN: u32 = 2;
const APP: u32 = 1000;
const SHIPPER: u32 = 3;
const KEY_ID: [u8; 16] = [9; 16];
const SEED: [u8; 32] = [1; 32];
const BOUND: u64 = 200 * 1024;
const SESSIONS: u32 = 330;

fn cfg(dir: &Path, clock: &Arc<AtomicU64>) -> Config {
    let issuer = ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap();
    let mut c = Config::new(dir, STORE);
    let clock = Arc::clone(clock);
    c.clock = Arc::new(move || clock.load(Ordering::SeqCst));
    c.admins = BTreeSet::from([ADMIN]);
    c.receipts = Some(ReceiptSetup::new(
        vec![PinnedKey {
            key_id: KEY_ID,
            public_key: issuer.public_key(),
        }],
        Trust::Receipts,
        Profile::Development,
        BTreeSet::from([SHIPPER]),
    ));
    c
}

fn policy() -> Policy {
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([APP]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
}

fn request() -> Request {
    Request {
        action: Action::Authorize,
        uid: APP,
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: BTreeSet::from(["read".to_string()]),
        destination: Some("api.example".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    }
}

fn wall_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sessions(rt: &Runtime, from: u32, n: u32) {
    for i in from..from + n {
        let b = i.to_be_bytes();
        let mut nonce = [50u8; 16];
        nonce[..4].copy_from_slice(&b);
        let mut service = [1u8; 16];
        service[..4].copy_from_slice(&b);
        rt.prepare_session(
            APP,
            SessionIds {
                service_id: service,
                incarnation_id: [101; 16],
                nonce,
                digest: [8; 32],
                job_deadline: None,
            },
            request(),
        )
        .unwrap();
    }
}

fn info(e: &ccsd_core::runtime::AuditEpoch) -> (StreamId, EpochInfo) {
    (
        StreamId {
            store_id: e.store_id,
            incarnation: e.incarnation,
            epoch: e.epoch,
        },
        EpochInfo {
            audit_key: e.audit_key,
            prev_head: e.prev_head,
            records: e.records,
            head_hash: e.head_hash,
        },
    )
}

/// How many signed records of `epoch` the journal file holds.
fn in_journal(dir: &Path, epoch: u64) -> u64 {
    let mut n = 0;
    replay_readonly(&dir.join("journal.log"), |_, a| {
        if let Some(a) = a {
            if AuditRecord::decode(&a.bytes).unwrap().stream_epoch == epoch {
                n += 1;
            }
        }
        Ok(())
    })
    .unwrap();
    n
}

struct World {
    dir: tempfile::TempDir,
    sink_dir: std::path::PathBuf,
    rt: Runtime,
    epoch1_records: u64,
    /// Core's clock: the wall time when the world was made, never advanced.
    clock: Arc<AtomicU64>,
}

/// A store that ran one epoch past the compaction share and restarted.
fn world() -> World {
    set_test_bounds(BOUND, 1 << 20);
    let dir = tempfile::tempdir().unwrap();
    let sink_dir = dir.path().join("sink");
    std::fs::create_dir_all(&sink_dir).unwrap();
    std::fs::set_permissions(
        &sink_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let clock = Arc::new(AtomicU64::new(wall_now()));
    let rt = Runtime::bootstrap(cfg(&store, &clock)).unwrap();
    rt.apply_policy(ADMIN, &policy().encode()).unwrap();
    sessions(&rt, 0, SESSIONS);
    let epoch1_records = rt.audit_epochs(SHIPPER).unwrap()[0].records;
    rt.shutdown_clean().map_err(|e| e.why).unwrap();
    let (rt, _) = Runtime::open(cfg(&store, &clock)).unwrap();
    sessions(&rt, SESSIONS, 5);
    let fill = rt.journal_fill(ADMIN).unwrap();
    assert!(fill.percent >= 50 && fill.percent < 75, "{fill:?}");
    World {
        dir,
        sink_dir,
        rt,
        epoch1_records,
        clock,
    }
}

impl World {
    /// Core's time, for the receipt's `retained_at`.
    fn now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn store(&self) -> std::path::PathBuf {
        self.dir.path().join("store")
    }

    fn sink(&self) -> LocalSink {
        LocalSink::open(&self.sink_dir).unwrap()
    }

    fn verifier(&self, tell_it_the_epochs: bool) -> Verifier {
        let epochs = self.rt.audit_epochs(SHIPPER).unwrap();
        let cur = epochs.last().unwrap();
        let mut v = Verifier::new(
            Box::new(self.sink()),
            cur.audit_key,
            cur.prev_head,
            ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap(),
        );
        if tell_it_the_epochs {
            v.set_epochs(epochs.iter().map(info)).unwrap();
        }
        v
    }

    /// Ships epoch `epoch`'s records above `after` to the sink, as the shipper
    /// does (`audit_history` for an earlier epoch, `audit_pull` for the current).
    fn ship(&self, epoch: u64, after: u64) {
        let sink = self.sink();
        let epochs = self.rt.audit_epochs(SHIPPER).unwrap();
        let (stream, _) = info(epochs.iter().find(|e| e.epoch == epoch).unwrap());
        let mut after = after;
        loop {
            let b = if epoch == epochs.last().unwrap().epoch {
                self.rt.audit_pull(SHIPPER, after, 256).unwrap()
            } else {
                self.rt.audit_history(SHIPPER, epoch, after, 256).unwrap()
            };
            if b.records.is_empty() {
                return;
            }
            for r in &b.records {
                let seq = AuditRecord::decode(&r.bytes).unwrap().sequence;
                sink.append(stream, seq, &object_bytes(r)).unwrap();
                after = seq;
            }
        }
    }

    /// The receipt for the current epoch's newest record, submitted to core.
    fn receipt(&self, v: &mut Verifier) -> Result<(), Refusal> {
        let epochs = self.rt.audit_epochs(SHIPPER).unwrap();
        let cur = epochs.last().unwrap();
        let (stream, i) = info(cur);
        let r = v.request_receipt(stream, i.records, i.head_hash, self.now())?;
        self.rt
            .submit_receipt(SHIPPER, &r.bytes, r.signature)
            .unwrap();
        Ok(())
    }

    fn acknowledged(&self) -> u64 {
        self.rt.audit_status(SHIPPER).unwrap().acknowledged
    }
}

#[test]
fn earlier_epoch_records_not_yet_retained_are_never_dropped() {
    let w = world();
    let mut v = w.verifier(true);
    // Only the current epoch is shipped. Epoch 1 lives in core's journal alone.
    w.ship(2, 0);
    assert_eq!(in_journal(&w.store(), 1), w.epoch1_records);
    let refused = w.receipt(&mut v).unwrap_err();
    assert!(
        matches!(refused, Refusal::EarlierEpoch { epoch: 1, .. }),
        "{refused:?}"
    );
    assert_eq!(w.acknowledged(), 0);
    w.rt.receipt_tick().unwrap();
    // The journal is past the compaction share and nothing was cut.
    assert!(w.rt.journal_fill(ADMIN).unwrap().percent >= 50);
    assert_eq!(in_journal(&w.store(), 1), w.epoch1_records);

    // Epoch 1 is shipped, the receipt is signed, core compacts.
    w.ship(1, 0);
    w.receipt(&mut v).unwrap();
    assert!(w.acknowledged() > 0);
    w.rt.receipt_tick().unwrap();
    assert!(w.rt.journal_fill(ADMIN).unwrap().percent < 50);
    assert_eq!(
        in_journal(&w.store(), 1),
        0,
        "compaction dropped the records"
    );
    // Nothing was lost: the sink holds epoch 1 in full and it verifies.
    let epochs = w.rt.audit_epochs(SHIPPER).unwrap();
    let (s1, i1) = info(&epochs[0]);
    assert_eq!(i1.records, w.epoch1_records);
    let mut fresh = w.verifier(true);
    assert!(fresh
        .request_receipt(s1, i1.records, i1.head_hash, 1_000)
        .is_ok());
}

#[test]
fn defeat_run_without_the_epoch_gate_unshipped_records_are_dropped() {
    let w = world();
    // A verifier that was never told core's epochs: the gate is not there.
    let mut v = w.verifier(false);
    w.ship(2, 0);
    w.receipt(&mut v)
        .expect("with no gate the receipt is signed");
    w.rt.receipt_tick().unwrap();
    assert_eq!(in_journal(&w.store(), 1), 0);
    // Epoch 1 is in neither core's journal nor the sink: a later gated
    // verifier cannot retain it.
    let epochs = w.rt.audit_epochs(SHIPPER).unwrap();
    let (s1, i1) = info(&epochs[0]);
    assert!(i1.records > 0);
    let mut gated = w.verifier(true);
    assert!(gated
        .request_receipt(s1, i1.records, i1.head_hash, w.now())
        .is_err());
    assert!(w
        .rt
        .audit_history(SHIPPER, 1, 0, 256)
        .unwrap()
        .records
        .is_empty());
}
