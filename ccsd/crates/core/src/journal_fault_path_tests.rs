//! The fault paths of `journal_fault_tests` that had no test, the latched
//! `TooManyIncidents` refusal and the signing refusal bound under a failed
//! random source (feature `ccsd-owed-records-on-every-fault-exit`).

use super::*;
use crate::audit::OUTCOME_ERASE_INCOMPLETE;
use crate::seal::SealError;
use crate::typed_sign::{AuditRefused, ReleaseAudit};
use crate::vault::VaultFault;

fn appends_left(rt: &Runtime, n: u64) {
    rt.journal_appends_left(n);
}

/// The records written after `before`, once the journal writes again and one
/// call has recorded the failure.
fn healed(e: &Env, rt: &Runtime, before: usize) -> Vec<(u8, u16)> {
    write_fault(rt).store(false, Ordering::SeqCst);
    appends_left(rt, u64::MAX);
    rt.require_recorded().unwrap();
    rt.verify_audit().unwrap();
    e.records()[before..].to_vec()
}

fn unwritable_start(e: &Env) -> Config {
    let mut c = e.cfg();
    // Development trust is declared by a record at every start.
    if let Some(r) = c.receipts.as_mut() {
        r.trust = Trust::DevelopmentShipperAck;
    }
    c.fail_appends_after_start = true;
    c
}

/// A start that cannot write what it owes the journal answers nothing: it does
/// not open.
#[test]
fn a_start_that_cannot_write_does_not_open() {
    let fault = Some(Refusal::JournalFault);
    // The receipt tracker's first event, at bootstrap and at a later start.
    let e = env(true, false);
    assert_eq!(Runtime::bootstrap(unwritable_start(&e)).err(), fault);
    let e = env(true, false);
    drop(e.rt());
    assert_eq!(Runtime::open(unwritable_start(&e)).err(), fault);
    // The invalidation of a session an unclean stop left open.
    let e = env(false, false);
    let rt = e.rt();
    e.active(&rt);
    drop(rt);
    assert!(!e.marker());
    assert_eq!(Runtime::open(unwritable_start(&e)).err(), fault);
    // The record of an earlier life's fault: the marker stays for the next.
    assert!(e.marker());
    assert_eq!(Runtime::open(unwritable_start(&e)).err(), fault);
    assert!(e.marker());
    Runtime::open(e.cfg()).unwrap();
    assert!(!e.marker());
}

#[test]
fn an_owed_record_that_fails_again_stays_owed() {
    let e = env(false, false);
    let rt = e.rt();
    e.active(&rt);
    e.time.fetch_add(61, Ordering::SeqCst);
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert_eq!(rt.expire_due(), Err(Refusal::JournalFault));
    let before = e.records().len();
    // The failure's record is written and the owed one is not.
    write_fault(&rt).store(false, Ordering::SeqCst);
    appends_left(&rt, 1);
    assert_eq!(rt.expire_due(), Err(Refusal::JournalFault));
    assert_eq!(e.records()[before..], [FAULT]);
    assert_eq!(
        healed(&e, &rt, before),
        [
            FAULT,
            FAULT,
            (AuditAction::Invalidate as u8, OUTCOME_ALLOWED)
        ]
    );
}

#[test]
fn a_source_pause_the_journal_cannot_record_is_owed() {
    let e = env(false, false);
    let rt = e.rt();
    write_fault(&rt).store(true, Ordering::SeqCst);
    let f = Err(Refusal::JournalFault);
    assert_eq!(rt.report_source_health(MONITOR, SOURCE, false), f);
    // A repeat changes nothing, so it owes nothing: one record follows.
    assert_eq!(rt.report_source_health(MONITOR, SOURCE, false), f);
    // Refusals of the calls open to denials are by name too.
    assert_eq!(rt.report_source_health(MONITOR, "unknown", false), f);
    let mut elsewhere = incident(1);
    elsewhere.source = "unknown".into();
    assert_eq!(
        rt.record_incidents(MONITOR, &[elsewhere]).err(),
        Some(Refusal::JournalFault)
    );
    let before = e.records().len();
    assert_eq!(
        healed(&e, &rt, before),
        [
            FAULT,
            (AuditAction::SourceHealth as u8, OUTCOME_ALLOWED + 1)
        ]
    );
}

fn incident(n: u8) -> Incident {
    Incident {
        source: SOURCE.to_string(),
        generation: 1,
        at: Position {
            segment: 0,
            offset: u64::from(n),
        },
        length: 1,
        fingerprint: [n; 32],
        lease: None,
        detector_version: 1,
    }
}

/// The incident and the denial are written, and the close of the denied
/// session is not: the report is refused by name and the denial holds.
#[test]
fn a_leak_report_whose_session_close_cannot_be_recorded_is_journal_fault() {
    let e = env(false, false);
    let rt = e.rt();
    let id = e.active(&rt);
    let mut leak = incident(1);
    leak.lease = Some(id);
    appends_left(&rt, 2);
    assert_eq!(
        rt.record_incidents(MONITOR, &[leak]).err(),
        Some(Refusal::JournalFault)
    );
    drop(rt);
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert!(rt.inner.lock().unwrap().denied.contains(&Scope::Lease(id)));
}

// ---- TooManyIncidents ------------------------------------------------------

/// A runtime whose incident store is full, in memory.
fn full_incident_store(rt: &Runtime) {
    let mut g = rt.inner.lock().unwrap();
    for n in 0..MAX_INCIDENTS as u64 {
        g.incidents.insert(
            (SOURCE.to_string(), 9, 0, n, 1),
            monitor_ops::StoredIncident {
                length: 1,
                fingerprint: [0; 32],
                lease: None,
                time: 1_000,
            },
        );
    }
}

#[test]
fn a_too_many_incidents_refusal_is_latched_and_survives_a_restart() {
    for faulted in [false, true] {
        let e = env(false, false);
        let rt = e.rt();
        let id = e.active(&rt);
        full_incident_store(&rt);
        let mut leak = incident(1);
        leak.lease = Some(id);
        write_fault(&rt).store(faulted, Ordering::SeqCst);
        let want = if faulted {
            Refusal::JournalFault
        } else {
            Refusal::Monitor(MonitorFault::TooManyIncidents)
        };
        assert_eq!(rt.record_incidents(MONITOR, &[leak]).err(), Some(want));
        drop(rt);
        let (rt, report) = Runtime::open(e.cfg()).unwrap();
        assert_eq!(report.latch_newer_than_journal, faulted);
        if rt.state().unwrap() == State::ReconcileRequired {
            rt.confirm_reconcile(RESPONDER).unwrap();
        }
        assert!(rt.inner.lock().unwrap().denied.contains(&Scope::Lease(id)));
        assert_eq!(
            rt.authorize_use(APP, id, e.live()).err(),
            Some(Refusal::Denied),
            "faulted {faulted}"
        );
    }
}

// ---- refusals of the releases and of signing --------------------------------

#[test]
fn a_release_refusal_that_cannot_be_recorded_is_journal_fault() {
    let e = env(true, false);
    let rt = e.rt();
    // Past the audit deadline: each release refuses, with a record.
    e.time.fetch_add(70, Ordering::SeqCst);
    type Call = fn(&Runtime) -> Option<Refusal>;
    let calls: [(&str, Call); 6] = [
        ("static", |rt| rt.release_static_secret(APP, "/app/k").err()),
        ("hash", |rt| rt.release_password_hash(APP, "/app/k").err()),
        ("verifier", |rt| {
            rt.release_scram_verifier(APP, "/app/k").err()
        }),
        ("env", |rt| {
            rt.release_static_secret_env(APP, [1; 16], "K", "/app/k")
                .err()
        }),
        ("verifier env", |rt| {
            rt.release_scram_verifier_env(APP, [1; 16], "K", "/app/k")
                .err()
        }),
        ("app jwt", |rt| {
            rt.sign_app_jwt(BROKER, "/app/k", b"x").err()
        }),
    ];
    for (name, call) in calls {
        let before = e.records();
        write_fault(&rt).store(true, Ordering::SeqCst);
        assert_eq!(call(&rt), Some(Refusal::JournalFault), "{name}");
        assert_eq!(e.records(), before, "{name}");
        write_fault(&rt).store(false, Ordering::SeqCst);
        assert_eq!(call(&rt), Some(Refusal::AuditDeadline), "{name}");
        assert_eq!(e.records().len(), before.len() + 2, "{name}");
    }
}

#[test]
fn a_seal_service_refusal_the_journal_cannot_record_is_owed() {
    let e = env(false, false);
    let rt = e.rt();
    write_fault(&rt).store(true, Ordering::SeqCst);
    let fault = VaultFault::Seal(SealError::ServiceNotAuthenticated);
    assert_eq!(
        rt.inner.lock().unwrap().poison_vault(APP, &fault),
        Refusal::JournalFault
    );
    let before = e.records().len();
    let after = healed(&e, &rt, before);
    assert_eq!(after[0], FAULT);
    assert_eq!(after[1].0, AuditAction::SealServiceRefused as u8);
}

#[test]
fn an_unreadable_signing_key_whose_record_failed_is_recorded_when_named_again() {
    let e = env(false, false);
    let rt = e.rt();
    let name = |rt: &Runtime| rt.inner.lock().unwrap().note_unreadable(ADMIN, "/k");
    write_fault(&rt).store(true, Ordering::SeqCst);
    name(&rt);
    let before = e.records().len();
    assert_eq!(healed(&e, &rt, before), [FAULT]);
    name(&rt);
    assert_eq!(
        e.records()[before + 1].0,
        AuditAction::SigningKeyChange as u8
    );
}

#[test]
fn a_receipt_alert_the_journal_cannot_record_is_recorded_by_a_later_tick() {
    let e = env(true, false);
    let rt = e.rt();
    e.time.fetch_add(70, Ordering::SeqCst);
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert_eq!(rt.receipt_tick(), Err(Refusal::JournalFault));
    write_fault(&rt).store(false, Ordering::SeqCst);
    let before = e.records().len();
    rt.receipt_tick().unwrap();
    let after = &e.records()[before..];
    assert_eq!(after[0], FAULT);
    assert_eq!(after[1].0, AuditAction::ReceiptAlert as u8);
}

#[test]
fn an_audit_key_rotation_whose_new_epoch_cannot_be_written_is_journal_fault() {
    let e = env(false, false);
    let rt = e.rt();
    let epochs = rt.inner.lock().unwrap().epoch_log.len();
    // The rotation's record is written and the new epoch is not.
    appends_left(&rt, 1);
    assert_eq!(
        rt.rotate_audit_key(ADMIN).err(),
        Some(Refusal::JournalFault)
    );
    assert_eq!(rt.inner.lock().unwrap().epoch_log.len(), epochs);
    let before = e.records().len();
    assert_eq!(healed(&e, &rt, before)[0], FAULT);
}

#[test]
fn a_clean_stop_whose_marker_cannot_be_written_is_refused() {
    // With a refusal summary pending, which fails first, and without one.
    for refusals in [0, 33] {
        let e = env(false, false);
        let rt = e.rt();
        for _ in 0..refusals {
            signing_refusal(&rt).unwrap();
        }
        write_fault(&rt).store(true, Ordering::SeqCst);
        let Err(refused) = rt.shutdown_clean() else {
            panic!("a clean stop with no marker written")
        };
        assert_eq!(refused.why, Refusal::JournalFault, "{refusals}");
        drop(refused);
        assert!(e.marker());
    }
}

#[test]
fn a_migration_erase_record_the_journal_cannot_take_is_owed() {
    let e = env(false, false);
    let rt = e.rt();
    write_fault(&rt).store(true, Ordering::SeqCst);
    let wrote = rt
        .inner
        .lock()
        .unwrap()
        .audit_erase(ADMIN, OUTCOME_ERASE_INCOMPLETE, [1; 32]);
    assert_eq!(wrote, Err(Refusal::JournalFault));
    let before = e.records().len();
    assert_eq!(
        healed(&e, &rt, before),
        [
            FAULT,
            (AuditAction::MigrationErase as u8, OUTCOME_ERASE_INCOMPLETE)
        ]
    );
}

/// One signing refusal of [`APP`], and whether it was recorded.
fn signing_refusal(rt: &Runtime) -> Result<(), AuditRefused> {
    rt.refused(APP, None, 1, [0; 32])
}

#[test]
fn a_refusal_summary_the_journal_cannot_record_answers_journal_fault() {
    let e = env(false, false);
    let rt = e.rt();
    // One more than a window writes: the last is counted for the summary.
    for _ in 0..33 {
        signing_refusal(&rt).unwrap();
    }
    e.time.fetch_add(61, Ordering::SeqCst);
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert!(matches!(
        signing_refusal(&rt),
        Err(AuditRefused::Runtime(25))
    ));
}

/// A refusal the failed random source left without a record takes none of the
/// UID's bound: nothing remembers it as written.
#[test]
fn a_signing_refusal_the_random_source_fails_takes_no_slot() {
    let e = env(false, false);
    let rt = e.rt();
    rt.fail_random(true);
    for _ in 0..32 {
        assert!(matches!(
            signing_refusal(&rt),
            Err(AuditRefused::Runtime(99))
        ));
    }
    rt.fail_random(false);
    let before = e.records().len();
    for _ in 0..32 {
        signing_refusal(&rt).unwrap();
    }
    assert_eq!(e.records().len(), before + 32);
}

/// ADR 0010: with the marker unwritable too, the call is still refused by name
/// and the next start still reconciles. It writes no record of the fault.
#[test]
fn a_fault_whose_marker_cannot_be_written_still_refuses_and_reconciles() {
    let e = env(false, false);
    let rt = e.rt();
    // A directory in the marker's place: it cannot be created as a file.
    let marker = e.dir.path().join("journal.fault");
    std::fs::create_dir(&marker).unwrap();
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert_eq!(refused_prepare(&rt), Err(Refusal::JournalFault));
    assert_eq!(refused_prepare(&rt), Err(Refusal::JournalFault));
    drop(rt);
    std::fs::remove_dir(&marker).unwrap();
    let before = e.records().len();
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert!(report.unclean_shutdown);
    assert_eq!(rt.state().unwrap(), State::ReconcileRequired);
    assert!(!e.records()[before..].contains(&FAULT));
}
