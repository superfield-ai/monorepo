//! After a journal write or fsync failure core answers nothing that has no
//! durable record (ADR 0010, feature
//! `ccsd-audit-durability-after-journal-fault`). Each defeat run turns the
//! fail-closed state off and sees an answer with no record.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ccsd_protocol::Message;

use super::*;
use crate::daemon::{Config as DaemonConfig, Daemon};
use crate::journal::replay_readonly;
use crate::log_source::Position;
use crate::platform::Profile;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::provider_client::WireError;
use crate::receipt::{PinnedKey, Receipt, ReceiptIssuer, SignedReceipt, Trust};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const SHIPPER: u32 = 3;
const RESPONDER: u32 = 4;
const MONITOR: u32 = 5;
const BROKER: u32 = 6;
const KEY_ID: [u8; 16] = [4; 16];
const SOURCE: &str = "logs";
const FAULT: (u8, u16) = (AuditAction::JournalFault as u8, 125);

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    issuer: ReceiptIssuer,
    receipts: bool,
    defeat: bool,
}

fn env(receipts: bool, defeat: bool) -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        issuer: ReceiptIssuer::from_seed(&[5; 32], KEY_ID).unwrap(),
        receipts,
        defeat,
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.admins = BTreeSet::from([ADMIN]);
        c.responders = BTreeSet::from([RESPONDER]);
        c.monitors = BTreeSet::from([MONITOR]);
        c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_fail_closed = self.defeat;
        c.brokers = [(BROKER, "prov".to_string())].into_iter().collect();
        c.receipts = self.receipts.then(|| ReceiptSetup {
            pinned: vec![PinnedKey {
                key_id: KEY_ID,
                public_key: self.issuer.public_key(),
            }],
            trust: Trust::Receipts,
            profile: Profile::Development,
            shippers: BTreeSet::from([SHIPPER]),
            verifiers: BTreeSet::new(),
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_trust_unsigned_ack: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_skip_hash_match: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_keep_pins: Vec::new(),
        });
        c
    }

    fn rt(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        let mut p = policy(vec![rule(
            "app",
            RuleKind::Allow,
            "/app/**",
            Constraints {
                max_local_lifetime_secs: Some(60),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        )]);
        p.policy_epoch = 1;
        rt.apply_policy(ADMIN, &p.encode()).unwrap();
        rt.report_source_health(MONITOR, SOURCE, true).unwrap();
        rt
    }

    /// The audit records the journal holds: action and outcome.
    fn records(&self) -> Vec<(u8, u16)> {
        let mut out = Vec::new();
        replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                out.push((r.action, r.outcome));
            }
            Ok(())
        })
        .unwrap();
        out
    }

    fn marker(&self) -> bool {
        self.dir.path().join("journal.fault").exists()
    }

    fn receipt(&self, b: &AuditBatch) -> SignedReceipt {
        self.issuer.sign(Receipt {
            store_id: b.store_id,
            store_incarnation: b.incarnation,
            stream_epoch: b.epoch,
            sequence: b.head,
            record_hash: b.records.last().unwrap().hash(),
            retained_at: self.time.load(Ordering::SeqCst),
            receipt_key_id: KEY_ID,
        })
    }

    fn live(&self) -> Liveness {
        Liveness {
            incarnation_id: [1; 16],
            observed_at: self.time.load(Ordering::SeqCst),
        }
    }

    /// A prepared and bound session.
    fn active(&self, rt: &Runtime) -> [u8; 16] {
        let id = rt.prepare_session(APP, ids(1), req()).unwrap();
        let evidence = Evidence {
            incarnation_id: [1; 16],
            nonce: [1; 16],
            service_id: [1; 16],
            digest: [1; 32],
            observed_at: self.time.load(Ordering::SeqCst),
        };
        rt.bind_session(APP, id, evidence).unwrap();
        id
    }
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n; 16],
        nonce: [n; 16],
        digest: [n; 32],
        job_deadline: None,
    }
}

fn req() -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r
}

/// A prepare the policy refuses.
fn refused_prepare(rt: &Runtime) -> Result<[u8; 16], Refusal> {
    let mut r = req();
    r.local_lifetime_secs = SESSION_MAX_LIFETIME_SECS + 1;
    rt.prepare_session(APP, ids(7), r)
}

fn write_fault(rt: &Runtime) -> Arc<AtomicBool> {
    Arc::clone(&rt.inner.lock().unwrap().journal.fail_appends)
}

/// Runs `call` with every journal write failing, and says whether it wrote a
/// record.
fn under_write_fault<T>(e: &Env, rt: &Runtime, call: impl FnOnce() -> T) -> (T, bool) {
    let before = e.records();
    write_fault(rt).store(true, Ordering::SeqCst);
    let out = call();
    (out, e.records() != before)
}

// ---- refuse ----------------------------------------------------------------

#[test]
fn a_refusal_that_cannot_be_recorded_is_journal_fault() {
    let e = env(false, false);
    let rt = e.rt();
    let (out, wrote) = under_write_fault(&e, &rt, || refused_prepare(&rt));
    assert_eq!((out, wrote), (Err(Refusal::JournalFault), false));
    assert_eq!(Refusal::JournalFault.code(), 25);
    assert!(e.marker());
}

#[test]
fn defeat_run_a_refusal_is_answered_with_no_record() {
    let e = env(false, true);
    let rt = e.rt();
    let (out, wrote) = under_write_fault(&e, &rt, || refused_prepare(&rt));
    assert!(matches!(out, Err(Refusal::Policy(_))), "{out:?}");
    assert!(!wrote);
}

// ---- flush_receipt_events --------------------------------------------------

/// A valid receipt, then a shipper acknowledgement core refuses: both audited
/// by `flush_receipt_events`.
fn receipt_answer(defeat: bool, own_ack: bool) -> (Result<u64, Refusal>, u64, bool) {
    let e = env(true, defeat);
    let rt = e.rt();
    let batch = rt.audit_pull(SHIPPER, 0, 256).unwrap();
    let signed = e.receipt(&batch);
    let (out, wrote) = under_write_fault(&e, &rt, || {
        if own_ack {
            rt.shipper_ack(SHIPPER, batch.head)
        } else {
            rt.submit_receipt(SHIPPER, &signed.bytes, signed.signature)
        }
    });
    (out, batch.head, wrote)
}

#[test]
fn a_receipt_whose_event_cannot_be_recorded_is_journal_fault() {
    for own_ack in [false, true] {
        let (out, _, wrote) = receipt_answer(false, own_ack);
        assert_eq!((out, wrote), (Err(Refusal::JournalFault), false));
    }
}

#[test]
fn defeat_run_a_receipt_is_answered_with_no_record() {
    let (out, head, wrote) = receipt_answer(true, false);
    assert_eq!((out, wrote), (Ok(head), false));
    let (out, _, wrote) = receipt_answer(true, true);
    assert!(matches!(out, Err(Refusal::Receipt(_))), "{out:?}");
    assert!(!wrote);
}

// ---- close_session ---------------------------------------------------------

/// The sweep's answer, or a use's, for an expired session whose close cannot
/// be written.
fn expiry_answers(defeat: bool) -> (Result<usize, Refusal>, Result<(), Refusal>) {
    let sweep = {
        let e = env(false, defeat);
        let rt = e.rt();
        e.active(&rt);
        e.time.fetch_add(61, Ordering::SeqCst);
        let (out, wrote) = under_write_fault(&e, &rt, || rt.expire_due());
        assert!(!wrote);
        out.map(|closed| closed.len())
    };
    let used = {
        let e = env(false, defeat);
        let rt = e.rt();
        let id = e.active(&rt);
        e.time.fetch_add(61, Ordering::SeqCst);
        let (out, wrote) = under_write_fault(&e, &rt, || rt.authorize_use(APP, id, e.live()));
        assert!(!wrote);
        out.map(|_| ())
    };
    (sweep, used)
}

#[test]
fn a_session_close_that_cannot_be_recorded_is_journal_fault() {
    assert_eq!(
        expiry_answers(false),
        (Err(Refusal::JournalFault), Err(Refusal::JournalFault))
    );
}

#[test]
fn defeat_run_a_session_close_is_answered_with_no_record() {
    assert_eq!(expiry_answers(true), (Ok(1), Err(Refusal::Expired)));
}

// ---- what took effect before its record ------------------------------------

/// A receipt moves the acknowledged sequence before its event is written, and a
/// session closes before its record is.
#[test]
fn records_of_what_took_effect_are_written_before_anything_shows_it() {
    let e = env(true, false);
    let rt = e.rt();
    e.active(&rt);
    let batch = rt.audit_pull(SHIPPER, 0, 256).unwrap();
    let signed = e.receipt(&batch);
    let fail = write_fault(&rt);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.submit_receipt(SHIPPER, &signed.bytes, signed.signature),
        Err(Refusal::JournalFault)
    );
    let before = e.records().len();
    fail.store(false, Ordering::SeqCst);
    assert_eq!(rt.audit_status(ADMIN).unwrap().acknowledged, batch.head);
    assert_eq!(
        e.records()[before..],
        [FAULT, (AuditAction::ReceiptAdvanced as u8, OUTCOME_ALLOWED)]
    );

    e.time.fetch_add(61, Ordering::SeqCst);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(rt.expire_due(), Err(Refusal::JournalFault));
    let before = e.records().len();
    fail.store(false, Ordering::SeqCst);
    assert_eq!(rt.expire_due(), Ok(Vec::new()));
    assert_eq!(
        e.records()[before..],
        [FAULT, (AuditAction::Invalidate as u8, OUTCOME_ALLOWED)]
    );
    rt.verify_audit().unwrap();
}

#[test]
fn a_workload_key_call_and_a_stranger_s_denial_are_refused_by_name() {
    let e = env(false, false);
    let rt = Arc::new(e.rt());
    let socket = e.dir.path().join("s");
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    let (sock, served) = (socket.clone(), Arc::clone(&rt));
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let daemon = Daemon::bind(DaemonConfig {
                    socket_path: sock,
                    allowed_uids: BTreeSet::from([me]),
                    frame_deadline: Duration::from_secs(5),
                })
                .unwrap()
                .with_runtime(served);
                let _ = daemon.run().await;
            });
    });
    let started = Instant::now();
    while !socket.exists() {
        assert!(started.elapsed().as_secs() < 5, "daemon did not bind");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The client turns a refusal into an error that names it.
    let create = || {
        crate::provider_client::ProviderClient::new(&socket)
            .call(Message::KeyCreate)
            .map(|reply| matches!(reply, Message::KeyInfo { .. }))
    };
    assert_eq!(create(), Ok(true));
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert_eq!(refused_prepare(&rt), Err(Refusal::JournalFault));
    assert_eq!(create(), Err(WireError::Refused("JournalFault".into())));
    let f = Some(Refusal::JournalFault);
    assert_eq!(rt.deny(APP, Scope::Store).err(), f);
    assert_eq!(rt.emergency_stop(APP, Scope::Store).err(), f);
    assert_eq!(rt.report_source_health(APP, SOURCE, false).err(), f);
    assert_eq!(rt.record_incidents(APP, &[]).err(), f);
}

/// ADR 0010: a leak denial the journal cannot record is latched for every
/// lease the report names, and survives a restart.
#[test]
fn every_leak_denial_of_a_report_is_latched_when_the_journal_fails() {
    let e = env(false, false);
    let rt = e.rt();
    let incident = |n: u8| Incident {
        source: SOURCE.to_string(),
        generation: 1,
        at: Position {
            segment: 0,
            offset: u64::from(n),
        },
        length: 1,
        fingerprint: [n; 32],
        lease: Some([n; 16]),
        detector_version: 1,
    };
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert_eq!(
        rt.record_incidents(MONITOR, &[incident(1), incident(2)])
            .err(),
        Some(Refusal::JournalFault)
    );
    drop(rt);
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert!(report.latch_newer_than_journal);
    let g = rt.inner.lock().unwrap();
    for n in [1, 2] {
        assert!(g.denied.contains(&Scope::Lease([n; 16])), "lease {n}");
    }
}

// ---- the fail-closed state -------------------------------------------------

#[test]
fn every_operation_is_refused_until_the_failure_is_recorded() {
    let e = env(true, false);
    let rt = e.rt();
    let id = e.active(&rt);
    let batch = rt.audit_pull(SHIPPER, 0, 256).unwrap();
    let signed = e.receipt(&batch);
    let fail = write_fault(&rt);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(refused_prepare(&rt), Err(Refusal::JournalFault));
    let before = e.records();
    let f = Some(Refusal::JournalFault);
    assert_eq!(rt.prepare_session(APP, ids(2), req()).err(), f);
    assert_eq!(rt.authorize_use(APP, id, e.live()).err(), f);
    // A refusal that is normally given without any record, too.
    assert_eq!(rt.authorize_use(APP, [8; 16], e.live()).err(), f);
    assert_eq!(rt.audit_pull(APP, 0, 8).err(), f);
    assert_eq!(rt.audit_pull(SHIPPER, 0, 8).err(), f);
    assert_eq!(rt.audit_status(ADMIN).err(), f);
    assert_eq!(rt.audit_epochs(SHIPPER).err(), f);
    assert_eq!(
        rt.submit_receipt(SHIPPER, &signed.bytes, signed.signature)
            .err(),
        f
    );
    assert_eq!(rt.session_view(APP, id).err(), f);
    assert_eq!(rt.expire_due().err(), f);
    assert_eq!(rt.receipt_tick().err(), f);
    assert_eq!(rt.audit_gate_for(APP, AuditAction::KeySign).err(), f);
    assert_eq!(rt.apply_policy(APP, &[]).err(), f);
    assert_eq!(rt.rotate_audit_key(ADMIN).err(), f);
    assert_eq!(rt.confirm_reconcile(RESPONDER).err(), f);
    assert_eq!(e.records(), before, "nothing was recorded or answered");

    // The journal writes again: the failure is recorded first, then served.
    fail.store(false, Ordering::SeqCst);
    rt.authorize_use(APP, id, e.live()).unwrap();
    let after = e.records();
    assert_eq!(
        after[before.len()..],
        [FAULT, (AuditAction::SessionUse as u8, OUTCOME_ALLOWED)]
    );
    assert!(!e.marker());
    rt.verify_audit().unwrap();
    rt.shutdown_clean().map_err(|r| r.why).unwrap();
}

#[test]
fn a_denial_stays_possible_and_a_fault_refuses_a_clean_stop() {
    let e = env(false, false);
    let rt = e.rt();
    let id = e.active(&rt);
    write_fault(&rt).store(true, Ordering::SeqCst);
    // An unhealthy report pauses at once and says the record is missing.
    assert_eq!(
        rt.report_source_health(MONITOR, SOURCE, false),
        Err(Refusal::JournalFault)
    );
    assert!(rt.inner.lock().unwrap().source_health.is_empty());
    assert_eq!(rt.emergency_stop(RESPONDER, Scope::Principal(77)), Ok(()));
    // The latch is the denial's durable record (ADR 0010).
    assert_eq!(
        rt.deny(RESPONDER, Scope::Session(id)),
        Ok(DenialAck::Durable {
            journal_recorded: false
        })
    );
    let rt = match rt.shutdown_clean() {
        Ok(()) => panic!("a clean stop over an unrecorded failure"),
        Err(refused) => {
            assert_eq!(refused.why, Refusal::JournalFault);
            refused.runtime
        }
    };
    // The next start records the failure before it answers anything.
    drop(rt);
    assert!(e.marker());
    let before = e.records();
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert!(report.unclean_shutdown && report.latch_newer_than_journal);
    assert_eq!(e.records()[before.len()], FAULT);
    assert!(!e.marker());
    rt.verify_audit().unwrap();
}

// ---- a failed fsync --------------------------------------------------------

/// `audit_gate_for` after a failed fsync, the disk well again.
fn gate_after_a_failed_fsync(e: &Env, rt: &Runtime) -> Result<(), Refusal> {
    let fail = rt.journal_fail_syncs();
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.prepare_session(APP, ids(2), req()),
        Err(Refusal::JournalFault)
    );
    fail.store(false, Ordering::SeqCst);
    let before = e.records();
    let out = rt.audit_gate_for(APP, AuditAction::KeySign);
    assert_eq!(e.records(), before);
    out
}

#[test]
fn after_a_failed_fsync_the_audit_gate_refuses_by_name_until_a_restart_records_it() {
    let e = env(true, false);
    let rt = e.rt();
    assert_eq!(
        gate_after_a_failed_fsync(&e, &rt),
        Err(Refusal::JournalFault)
    );
    // For the life of the process: a later fsync proves nothing.
    assert_eq!(
        rt.audit_gate_for(APP, AuditAction::TypedSign),
        Err(Refusal::JournalFault)
    );
    assert_eq!(rt.state().unwrap(), State::Stopped);
    rt.crash_losing_unsynced();
    assert!(e.marker());
    let before = e.records();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert!(e.records()[before.len()..].contains(&FAULT));
    assert!(!e.marker());
    assert_eq!(rt.audit_gate_for(APP, AuditAction::KeySign), Ok(()));
    rt.verify_audit().unwrap();
}

#[test]
fn the_audit_gate_whose_own_refusal_cannot_be_fsynced_is_journal_fault() {
    let e = env(true, false);
    let rt = e.rt();
    e.time.fetch_add(70, Ordering::SeqCst);
    rt.journal_fail_syncs().store(true, Ordering::SeqCst);
    assert_eq!(
        rt.audit_gate_for(APP, AuditAction::KeySign),
        Err(Refusal::JournalFault)
    );
}

#[test]
fn defeat_run_after_a_failed_fsync_the_audit_gate_answers_with_no_record() {
    let e = env(true, true);
    let rt = e.rt();
    assert_eq!(gate_after_a_failed_fsync(&e, &rt), Ok(()));
}

#[path = "journal_fault_path_tests.rs"]
mod paths;
