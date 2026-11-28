//! The fault paths of `journal_fault_tests` that had no test, the latched
//! `TooManyIncidents` refusal and the signing refusal bound under a failed
//! random source (feature `ccsd-owed-records-on-every-fault-exit`).

use super::*;
use crate::audit::OUTCOME_ERASE_INCOMPLETE;
use crate::latch::source_scope;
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

// ---- the clear of a saved block ---------------------------------------------

/// Reports `report` to a full incident store. It is refused, healthy or not.
fn refused_report(rt: &Runtime, report: &[Incident]) {
    full_incident_store(rt);
    assert!(rt.record_incidents(MONITOR, report).is_err());
}

/// Restarts, confirming a reconcile when the restart asks for one.
fn restarted(e: &Env, rt: Runtime) -> Runtime {
    drop(rt);
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    if rt.state().unwrap() == State::ReconcileRequired {
        rt.confirm_reconcile(RESPONDER).unwrap();
    }
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    rt
}

fn denies(rt: &Runtime, scope: Scope) -> bool {
    rt.inner.lock().unwrap().denied.contains(&scope)
}

const CLEAR: u8 = AuditAction::IncidentBlockClear as u8;

#[test]
fn a_report_with_no_lease_blocks_its_source_until_an_administrator_clears_it() {
    for faulted in [false, true] {
        let e = env(false, false);
        let rt = e.rt();
        let id = e.active(&rt);
        rt.authorize_use(APP, id, e.live()).unwrap();
        full_incident_store(&rt);
        write_fault(&rt).store(faulted, Ordering::SeqCst);
        let want = if faulted {
            Refusal::JournalFault
        } else {
            Refusal::Monitor(MonitorFault::TooManyIncidents)
        };
        assert_eq!(
            rt.record_incidents(MONITOR, &[incident(1)]).err(),
            Some(want)
        );
        // Nothing is revoked: the source is frozen and the store is not denied.
        let block = source_scope(SOURCE);
        assert!(denies(&rt, block) && !denies(&rt, Scope::Store));
        write_fault(&rt).store(false, Ordering::SeqCst);
        let rt = restarted(&e, rt);
        assert!(denies(&rt, block), "faulted {faulted}");
        assert!(rt.frozen_sources().unwrap().contains(SOURCE));
        assert_eq!(
            rt.prepare_session(APP, ids(2), req())
                .and_then(|id| rt.bind_session(APP, id, bound(&e, 2))),
            Err(Refusal::SourceFrozen)
        );
        // The same report again takes no second slot of the latch.
        let slots = || {
            let g = rt.inner.lock().unwrap();
            g.latch.as_ref().unwrap().read().unwrap().next_free
        };
        let taken = slots();
        refused_report(&rt, &[incident(1)]);
        assert_eq!(slots(), taken);

        let before = e.records().len();
        assert_eq!(rt.clear_incident_blocks(APP), Err(Refusal::Unauthorized));
        assert_eq!(
            rt.clear_incident_blocks(RESPONDER),
            Err(Refusal::Unauthorized)
        );
        assert!(denies(&rt, block));
        assert_eq!(
            rt.clear_incident_blocks(ADMIN),
            Ok(ClearedBlocks {
                leases: vec![],
                sources: vec![SOURCE.to_string()],
            })
        );
        assert_eq!(
            rt.clear_incident_blocks(ADMIN),
            Err(Refusal::NoIncidentBlock)
        );
        assert_eq!(
            e.records()[before..],
            [
                (CLEAR, OUTCOME_DENIED_BASE + 41),
                (CLEAR, OUTCOME_DENIED_BASE + 41),
                (CLEAR, OUTCOME_ALLOWED),
                (CLEAR, OUTCOME_DENIED_BASE + 26),
            ]
        );
        assert!(!rt.frozen_sources().unwrap().contains(SOURCE));
        // The clear survives a restart, and new use of the source goes through.
        let rt = restarted(&e, rt);
        assert!(!denies(&rt, block));
        let id = rt.prepare_session(APP, ids(3), req()).unwrap();
        rt.bind_session(APP, id, bound(&e, 3)).unwrap();
        // A later refused report blocks it again.
        refused_report(&rt, &[incident(2)]);
        let rt = restarted(&e, rt);
        assert!(denies(&rt, block));
        rt.verify_audit().unwrap();
    }
}

fn bound(e: &Env, n: u8) -> Evidence {
    Evidence {
        incarnation_id: [n; 16],
        nonce: [n; 16],
        service_id: [n; 16],
        digest: [n; 32],
        observed_at: e.time.load(Ordering::SeqCst),
    }
}

#[test]
fn a_clear_lifts_the_blocks_alone_and_revives_no_session() {
    let e = env(false, false);
    let rt = e.rt();
    let id = e.active(&rt);
    // A stored leak, a responder's denial and an emergency stop.
    let mut stored = incident(7);
    stored.lease = Some([7; 16]);
    rt.record_incidents(MONITOR, &[stored.clone()]).unwrap();
    rt.deny(RESPONDER, Scope::Principal(55)).unwrap();
    let mut new = incident(1);
    new.lease = Some(id);
    let mut held = incident(2);
    held.lease = Some([2; 16]);
    let mut also = incident(3);
    also.lease = Some([3; 16]);
    // The report names the stored leak again, beside what is new.
    refused_report(&rt, &[stored, new, held, also]);
    // A responder denies a blocked lease, and another is stopped in memory.
    rt.deny(RESPONDER, Scope::Lease([2; 16])).unwrap();
    rt.emergency_stop(RESPONDER, Scope::Lease([3; 16])).unwrap();
    let cleared = rt.clear_incident_blocks(ADMIN).unwrap();
    let mut want = vec![id, [2; 16], [3; 16]];
    want.sort_unstable();
    let mut got = cleared.leases;
    got.sort_unstable();
    assert_eq!((got, cleared.sources), (want, vec![]));
    assert!(!denies(&rt, Scope::Lease(id)));
    for kept in [
        Scope::Lease([7; 16]),
        Scope::Lease([2; 16]),
        Scope::Lease([3; 16]),
        Scope::Principal(55),
    ] {
        assert!(denies(&rt, kept), "{kept:?}");
    }
    assert_eq!(
        rt.authorize_use(APP, id, e.live()).err(),
        Some(Refusal::Denied)
    );
    // The stop was memory alone. Everything durable is as it was.
    let rt = restarted(&e, rt);
    assert!(!denies(&rt, Scope::Lease(id)) && !denies(&rt, Scope::Lease([3; 16])));
    for kept in [
        Scope::Lease([7; 16]),
        Scope::Lease([2; 16]),
        Scope::Principal(55),
    ] {
        assert!(denies(&rt, kept), "{kept:?}");
    }
    assert_eq!(
        rt.authorize_use(APP, id, e.live()).err(),
        Some(Refusal::Denied)
    );
}

/// The block's session close was never written. A clear and a restart still
/// leave the session closed.
#[test]
fn a_cleared_block_leaves_its_session_closed_when_the_close_was_never_written() {
    let e = env(false, false);
    let rt = e.rt();
    let id = e.active(&rt);
    let mut leak = incident(1);
    leak.lease = Some(id);
    write_fault(&rt).store(true, Ordering::SeqCst);
    refused_report(&rt, &[leak]);
    write_fault(&rt).store(false, Ordering::SeqCst);
    // A later denial is journaled past the block's latch sequence, so nothing
    // but the clear itself tells the restart about the block.
    rt.deny(RESPONDER, Scope::Principal(55)).unwrap();
    rt.clear_incident_blocks(ADMIN).unwrap();
    rt.shutdown_clean().unwrap();
    let (rt, report) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(report.state, State::Normal);
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    assert_eq!(
        rt.authorize_use(APP, id, e.live()).err(),
        Some(Refusal::Denied)
    );
}

#[test]
fn a_clear_is_refused_while_it_cannot_be_recorded_and_in_team_mode() {
    let e = env(false, false);
    let rt = e.rt();
    refused_report(&rt, &[incident(1)]);
    write_fault(&rt).store(true, Ordering::SeqCst);
    assert_eq!(rt.clear_incident_blocks(ADMIN), Err(Refusal::JournalFault));
    assert!(denies(&rt, source_scope(SOURCE)));
    write_fault(&rt).store(false, Ordering::SeqCst);
    // Unfreeze in team mode takes a quorum (ADR 0004).
    rt.inner.lock().unwrap().policy.as_mut().unwrap().mode = policy::Mode::Team;
    assert_eq!(
        rt.clear_incident_blocks(ADMIN),
        Err(Refusal::QuorumRequired)
    );
    assert!(denies(&rt, source_scope(SOURCE)));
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

#[test]
fn load_signing_keys_owes_the_record_of_a_replaced_seal_service() {
    let e = env(false, false);
    let rt = e.rt();
    rt.init_vault(ADMIN).unwrap();
    let keys = crate::keys::KeyStore::default();
    rt.signing_key_create(ADMIN, APP, "release", 1, &keys)
        .unwrap();
    // The start's key load writes no record before it opens a key.
    crate::runtime::seal_refusal_fault::owes_its_refusal(&rt, 0, 0, || {
        rt.load_signing_keys(&keys).err()
    });
}

/// A clean stop under a failed random source cannot write the summary of the
/// refusals it counted: it is refused by name and writes no marker. Once the
/// source answers, the stop writes the summary.
#[test]
fn a_clean_stop_that_cannot_write_a_signing_refusal_summary_is_refused_by_name() {
    const SUMMARY: (u8, u16) = (
        AuditAction::ReleaseManifestSign as u8,
        OUTCOME_DENIED_BASE + code_map::REFUSALS_SUPPRESSED,
    );
    let e = env(false, false);
    let rt = e.rt();
    for _ in 0..33 {
        signing_refusal(&rt).unwrap();
    }
    let before = e.records();
    rt.fail_random(true);
    let Err(refused) = rt.shutdown_clean() else {
        panic!("a clean stop with the summary unwritten")
    };
    assert_eq!(refused.why, Refusal::SigningSummaryUnwritten);
    assert_eq!(e.records(), before);
    let rt = refused.runtime;
    rt.fail_random(false);
    rt.shutdown_clean().unwrap();
    assert_eq!(e.records()[before.len()..], [SUMMARY]);
    let (_, report) = Runtime::open(e.cfg()).unwrap();
    assert!(!report.unclean_shutdown);
}

/// A process that exits on that refusal leaves no clean-shutdown marker, so
/// the next start reconciles. With nothing pending the stop goes through.
#[test]
fn a_refused_clean_stop_leaves_the_next_start_to_reconcile() {
    for (refusals, unclean) in [(33, true), (32, false)] {
        let e = env(false, false);
        let rt = e.rt();
        for _ in 0..refusals {
            signing_refusal(&rt).unwrap();
        }
        rt.fail_random(true);
        assert_eq!(rt.shutdown_clean().is_err(), unclean);
        let (_, report) = Runtime::open(e.cfg()).unwrap();
        assert_eq!(report.unclean_shutdown, unclean);
    }
}

#[path = "incident_block_followup_tests.rs"]
mod followups;
