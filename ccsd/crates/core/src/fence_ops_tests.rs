//! Writer fencing on the runtime (ADR 0027): a restored store serves nothing
//! until evidence activates it, evidence of each kind activates it, and after
//! activation an old incarnation is rejected. Evidence tier: advisory, one
//! process. The real daemon run is `tests/fence_wire_process.rs`.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::fencing::{
    Attestation, Exception, FenceSigner, FencingMode, Roster, Subject, Termination,
};
use crate::platform::Profile;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;
const OLD: [u8; 16] = [0xaa; 16];
const NEW: [u8; 16] = [0xbb; 16];

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000_000)),
    }
}

fn infra() -> FenceSigner {
    FenceSigner::from_seed(&[11; 32], [11; 16]).unwrap()
}

fn ops() -> Vec<FenceSigner> {
    (0..3u8)
        .map(|i| FenceSigner::from_seed(&[20 + i; 32], [20 + i; 16]).unwrap())
        .collect()
}

fn setup(profile: Profile, mode: FencingMode) -> FencingSetup {
    FencingSetup {
        config: FenceConfig::new(
            profile,
            mode,
            vec![infra().pinned()],
            Roster {
                keys: ops().iter().map(FenceSigner::pinned).collect(),
                threshold: 2,
            },
            900,
        ),
        item1: LocalItem1 {
            seal_peer: crate::operator_seal::SealPeer::own(),
            seal_socket: "/nonexistent/seal.sock".into(),
            provider_dir: "/nonexistent".into(),
            gateway_dir: "/nonexistent".into(),
        },
        old_instance: OLD,
        new_instance: NEW,
    }
}

impl Env {
    fn cfg(&self, fencing: Option<FencingSetup>) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.fencing = fencing;
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, s: u64) {
        self.time.fetch_add(s, Ordering::SeqCst);
    }
}

fn pol() -> Policy {
    policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )])
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    }
}

fn req() -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r
}

/// Host A's backup, and a target directory with A's KEK, restored under the
/// given fencing setup. The runtime is returned open and confirmed.
fn restored(fencing: Option<FencingSetup>) -> (Env, Runtime) {
    let src = env();
    let rt = Runtime::bootstrap(src.cfg(None)).unwrap();
    rt.apply_policy(ADMIN, &pol().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(
        ADMIN,
        APP,
        "/app/key",
        1,
        "prov-a",
        Zeroizing::new(b"SYNTHETIC-ROOT".to_vec()),
    )
    .unwrap();
    let backup = src.dir.path().join("backup.vault");
    let info = rt.backup_vault(ADMIN, &backup).unwrap();
    rt.shutdown_clean().unwrap();
    let t = env();
    let kek = t.dir.path().join("kek");
    std::fs::create_dir(&kek).unwrap();
    std::fs::set_permissions(&kek, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        src.dir.path().join("kek/software.kek"),
        kek.join("software.kek"),
    )
    .unwrap();
    let evidence = if fencing.is_some() {
        FencingEvidence::TrustedInfrastructure
    } else {
        FencingEvidence::DevelopmentUnfenced
    };
    let (rt, _) = Runtime::restore(
        t.cfg(fencing),
        &backup,
        RestoreRequest {
            uid: ADMIN,
            evidence,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Path(src.dir.path().join("denial.latch")),
            prior_seal_instance: None,
        },
    )
    .unwrap();
    rt.confirm_reconcile(RESPONDER).unwrap();
    (t, rt)
}

struct Fake;

impl Item1Backend for Fake {
    fn revoke_seal(&self, _: [u8; 16]) -> Result<(), String> {
        Ok(())
    }
    fn disable_providers(&self, _: [u8; 16]) -> Result<(), String> {
        Ok(())
    }
    fn remove_gateway(&self, _: [u8; 16]) -> Result<(), String> {
        Ok(())
    }
    fn record_incarnation(&self, _: &Request) -> Result<(), String> {
        Ok(())
    }
}

fn subject(v: &FenceView) -> Subject {
    Subject {
        store_id: v.request.store_id,
        old_instance: v.request.old_instance,
        new_incarnation: v.request.new_incarnation,
        nonce: v.request.nonce,
    }
}

fn term(e: &Env, v: &FenceView) -> crate::fencing::SignedTermination {
    infra().sign_termination(Termination {
        subject: subject(v),
        terminated_at: e.now(),
        not_after: e.now() + 600,
        key_id: [0; 16],
    })
}

/// What a grant needs: a policy, then a prepared session.
fn grant(rt: &Runtime, n: u8) -> Result<(), Refusal> {
    rt.prepare_session(APP, ids(n), req()).map(|_| ())
}

#[test]
fn a_restored_store_serves_nothing_until_activated_and_there_is_no_timeout() {
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    let v = rt.fence_view(ADMIN).unwrap();
    assert_eq!(v.state, FenceState::Fenced);
    assert_eq!(v.request.new_incarnation, 2);
    assert_eq!(v.missing.len(), 5, "four item 1 parts and item 2");
    let fenced = Refusal::Fence(FenceFault::Fenced);
    assert_eq!(rt.apply_policy(ADMIN, &pol().encode()), Err(fenced.clone()));
    assert_eq!(grant(&rt, 1), Err(fenced.clone()));
    // No timeout: a year later it still serves nothing.
    e.advance(365 * 24 * 3600);
    assert_eq!(grant(&rt, 2), Err(fenced.clone()));
    // Item 1 alone is not enough.
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    assert_eq!(
        rt.fence_view(ADMIN).unwrap().missing,
        vec![crate::fencing::Blocker::Item2]
    );
    assert_eq!(
        rt.fence_submit(ADMIN, FenceStep::Activate).err(),
        Some(Refusal::Fence(FenceFault::Blocked))
    );
    assert_eq!(grant(&rt, 3), Err(fenced));
    // A non-administrator reads and changes nothing.
    assert_eq!(rt.fence_view(APP).err(), Some(Refusal::Unauthorized));
    assert_eq!(
        rt.fence_submit(APP, FenceStep::Activate).err(),
        Some(Refusal::Unauthorized)
    );
}

#[test]
fn infrastructure_evidence_activates_and_serving_resumes_across_a_restart() {
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    let v = rt.fence_view(ADMIN).unwrap();
    // Forged: another instance. Refused, and the state is unchanged.
    let wrong = Subject {
        old_instance: [1; 16],
        ..subject(&v)
    };
    let forged = infra().sign_termination(Termination {
        subject: wrong,
        terminated_at: e.now(),
        not_after: e.now() + 600,
        key_id: [0; 16],
    });
    assert!(matches!(
        rt.fence_submit(ADMIN, FenceStep::Infrastructure(&forged)),
        Err(Refusal::Fence(FenceFault::Evidence(_)))
    ));
    assert_eq!(rt.fence_view(ADMIN).unwrap().item2, None);
    // A restart in the fenced state stays fenced.
    drop(rt);
    let (rt, _) =
        Runtime::open(e.cfg(Some(setup(Profile::Hardened, FencingMode::Infrastructure)))).unwrap();
    assert_eq!(grant(&rt, 1), Err(Refusal::Fence(FenceFault::Fenced)));
    let v = rt.fence_view(ADMIN).unwrap();
    rt.fence_submit(ADMIN, FenceStep::Infrastructure(&term(&e, &v)))
        .unwrap();
    let after = rt.fence_submit(ADMIN, FenceStep::Activate).unwrap();
    assert_eq!(after.state, FenceState::Activated);
    // The restored store holds no policy: apply one, then a grant is served.
    rt.confirm_reconcile(RESPONDER).ok();
    rt.apply_policy(ADMIN, &pol().encode()).unwrap();
    grant(&rt, 4).unwrap();
    // Activation is durable.
    drop(rt);
    let (rt, _) =
        Runtime::open(e.cfg(Some(setup(Profile::Hardened, FencingMode::Infrastructure)))).unwrap();
    assert_eq!(rt.fence_view(ADMIN).unwrap().state, FenceState::Activated);
}

#[test]
fn a_store_with_a_fence_log_does_not_open_without_fencing_configured() {
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    drop(rt);
    assert_eq!(
        Runtime::open(e.cfg(None)).err(),
        Some(Refusal::Fence(FenceFault::NotConfigured))
    );
}

#[test]
fn a_restore_with_fencing_refuses_the_development_exception() {
    let src = env();
    let rt = Runtime::bootstrap(src.cfg(None)).unwrap();
    rt.apply_policy(ADMIN, &pol().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    let backup = src.dir.path().join("b.vault");
    let info = rt.backup_vault(ADMIN, &backup).unwrap();
    rt.shutdown_clean().unwrap();
    let t = env();
    let kek = t.dir.path().join("kek");
    std::fs::create_dir(&kek).unwrap();
    std::fs::set_permissions(&kek, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        src.dir.path().join("kek/software.kek"),
        kek.join("software.kek"),
    )
    .unwrap();
    let r = Runtime::restore(
        t.cfg(Some(setup(
            Profile::Development,
            FencingMode::Infrastructure,
        ))),
        &backup,
        RestoreRequest {
            uid: ADMIN,
            evidence: FencingEvidence::DevelopmentUnfenced,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Unavailable,
            prior_seal_instance: None,
        },
    );
    assert!(matches!(
        r.err(),
        Some(Refusal::Vault(VaultFault::FencingRequired))
    ));
}

#[test]
fn the_quorum_exception_is_refused_hardened_and_taken_in_development() {
    let exc = |v: &FenceView, e: &Env, n: usize| {
        let record = Exception {
            subject: subject(v),
            signed_at: e.now(),
            not_after: e.now() + 600,
            end_condition: "until host A is rebuilt".into(),
        };
        let o = ops();
        crate::fencing::SignedException {
            signatures: o
                .iter()
                .take(n)
                .map(|s| s.sign_exception(&record))
                .collect(),
            record,
        }
    };
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    let v = rt.fence_view(ADMIN).unwrap();
    assert_eq!(
        rt.fence_submit(ADMIN, FenceStep::Unfenced(&exc(&v, &e, 2)))
            .err(),
        Some(Refusal::Fence(FenceFault::HardenedRefusesUnfenced))
    );
    assert_eq!(grant(&rt, 1), Err(Refusal::Fence(FenceFault::Fenced)));

    let (e, rt) = restored(Some(setup(
        Profile::Development,
        FencingMode::Infrastructure,
    )));
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    let v = rt.fence_view(ADMIN).unwrap();
    // One signer is below the threshold of two.
    assert!(matches!(
        rt.fence_submit(ADMIN, FenceStep::Unfenced(&exc(&v, &e, 1))),
        Err(Refusal::Fence(FenceFault::Evidence(_)))
    ));
    let after = rt
        .fence_submit(ADMIN, FenceStep::Unfenced(&exc(&v, &e, 2)))
        .unwrap();
    assert_eq!(after.state, FenceState::Activated);
    assert_eq!(
        after.unfenced_end_condition.as_deref(),
        Some("until host A is rebuilt")
    );
}

#[test]
fn manual_attestation_and_the_expiry_wait_activate() {
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Manual)));
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    let v = rt.fence_view(ADMIN).unwrap();
    let record = Attestation {
        subject: subject(&v),
        attested_at: e.now(),
        not_after: e.now() + 600,
    };
    let o = ops();
    let att = crate::fencing::SignedAttestation {
        signatures: o
            .iter()
            .take(2)
            .map(|s| s.sign_attestation(&record))
            .collect(),
        record,
    };
    rt.fence_submit(ADMIN, FenceStep::Manual(&att)).unwrap();
    assert_eq!(
        rt.fence_submit(ADMIN, FenceStep::Activate).unwrap().state,
        FenceState::Activated
    );

    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    assert!(matches!(
        rt.fence_submit(ADMIN, FenceStep::ExpiryWait),
        Err(Refusal::Fence(FenceFault::Evidence(_)))
    ));
    e.advance(901);
    rt.fence_submit(ADMIN, FenceStep::ExpiryWait).unwrap();
    assert_eq!(
        rt.fence_submit(ADMIN, FenceStep::Activate).unwrap().state,
        FenceState::Activated
    );
}

#[test]
fn after_activation_every_carrier_with_the_old_incarnation_is_rejected_and_audited() {
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    // Before activation nothing is admitted, not even the new incarnation.
    assert_eq!(
        rt.admit_incarnation(ADMIN, Carrier::Connection, 2),
        Err(Refusal::Fence(FenceFault::Fenced))
    );
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    let v = rt.fence_view(ADMIN).unwrap();
    rt.fence_submit(ADMIN, FenceStep::Infrastructure(&term(&e, &v)))
        .unwrap();
    rt.fence_submit(ADMIN, FenceStep::Activate).unwrap();
    let before = rt.verify_audit().unwrap();
    for c in [
        Carrier::Connection,
        Carrier::Approval,
        Carrier::ShareEnvelope,
        Carrier::Lease,
        Carrier::AuditRecord,
    ] {
        assert_eq!(
            rt.admit_incarnation(ADMIN, c, 1),
            Err(Refusal::Fence(FenceFault::OldIncarnation)),
            "{c:?}"
        );
        assert_eq!(rt.admit_incarnation(ADMIN, c, 2), Ok(()), "{c:?}");
    }
    assert_eq!(
        rt.verify_audit().unwrap(),
        before + 5,
        "each rejection is one audit record"
    );
}

#[test]
fn defeat_a_store_that_serves_before_activation_lets_a_grant_through() {
    let (_e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    // The honest gate refuses. The defeat run turns the gate off in the config
    // of a reopened runtime and the same grant goes through: the refusal
    // assertions above fail against it.
    assert_eq!(grant(&rt, 1), Err(Refusal::Fence(FenceFault::Fenced)));
    let dir = _e.dir.path().to_path_buf();
    drop(rt);
    let time = Arc::clone(&_e.time);
    let mut cfg = Config::new(&dir, STORE);
    cfg.responders = BTreeSet::from([RESPONDER]);
    cfg.admins = BTreeSet::from([ADMIN]);
    cfg.clock = Arc::new(move || time.load(Ordering::SeqCst));
    cfg.fencing = Some(setup(Profile::Hardened, FencingMode::Infrastructure));
    cfg.defeat_fence_gate = true;
    let (rt, _) = Runtime::open(cfg).unwrap();
    rt.confirm_reconcile(RESPONDER).ok();
    rt.apply_policy(ADMIN, &pol().encode()).unwrap();
    assert_eq!(
        grant(&rt, 2),
        Ok(()),
        "the defeated gate serves a fenced store"
    );
}

/// ADR 0010: a step `fence.log` took, whose audit record could not be written,
/// is recorded before the fence is shown again.
#[test]
fn a_fence_step_the_journal_cannot_record_is_recorded_before_anything_is_shown() {
    let (_e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    let before = rt.verify_audit().unwrap();
    let fail = rt.journal_fail_appends();
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).err(),
        Some(Refusal::JournalFault)
    );
    assert_eq!(rt.fence_view(ADMIN).err(), Some(Refusal::JournalFault));
    fail.store(false, Ordering::SeqCst);
    rt.fence_view(ADMIN).unwrap();
    // The failure's record and one for each of the four item 1 parts, at least.
    assert!(rt.verify_audit().unwrap() >= before + 5);
}

/// ADR 0025 decision 7: a step `fence.log` holds, whose record a process never
/// wrote, is recorded once by the next start.
#[test]
fn every_step_fence_log_holds_is_recorded_once_by_the_next_start() {
    let cfg = || setup(Profile::Development, FencingMode::Infrastructure);
    for unfenced in [false, true] {
        let (e, rt) = restored(Some(cfg()));
        rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
        let v = rt.fence_view(ADMIN).unwrap();
        let record = Exception {
            subject: subject(&v),
            signed_at: e.now(),
            not_after: e.now() + 600,
            end_condition: "until host A is rebuilt".into(),
        };
        let exception = crate::fencing::SignedException {
            signatures: ops()
                .iter()
                .take(2)
                .map(|s| s.sign_exception(&record))
                .collect(),
            record,
        };
        if !unfenced {
            rt.fence_submit(ADMIN, FenceStep::Infrastructure(&term(&e, &v)))
                .unwrap();
        }
        rt.journal_fail_appends().store(true, Ordering::SeqCst);
        let step = if unfenced {
            FenceStep::Unfenced(&exception)
        } else {
            FenceStep::Activate
        };
        assert_eq!(
            rt.fence_submit(ADMIN, step).err(),
            Some(Refusal::JournalFault)
        );
        drop(rt);
        for start in 0..2 {
            let (rt, _) = Runtime::open(e.cfg(Some(cfg()))).unwrap();
            let g = rt.inner.lock().unwrap();
            let logged = g.fence.as_ref().unwrap().logged_events().to_vec();
            drop(g);
            // requested, fenced, four item 1 parts, then two steps of the last
            // call, with the evidence before them when not unfenced.
            assert_eq!(logged.len(), if unfenced { 8 } else { 9 });
            for event in logged {
                let (action, outcome, detail) = event.audit_parts();
                let mut found = 0;
                crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
                    if let Some(a) = a {
                        let r = AuditRecord::decode(&a.bytes).unwrap();
                        if (r.action, r.outcome, r.detail) == (action as u8, outcome, detail) {
                            found += 1;
                        }
                    }
                    Ok(())
                })
                .unwrap();
                assert_eq!(found, 1, "{event:?}, unfenced {unfenced}, start {start}");
            }
            rt.verify_audit().unwrap();
        }
    }
}

/// ADR 0010: a rejected carrier that cannot be recorded is `JournalFault`, and
/// its record is owed.
#[test]
fn a_rejection_the_journal_cannot_record_is_journal_fault() {
    let (e, rt) = restored(Some(setup(Profile::Hardened, FencingMode::Infrastructure)));
    rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).unwrap();
    let v = rt.fence_view(ADMIN).unwrap();
    rt.fence_submit(ADMIN, FenceStep::Infrastructure(&term(&e, &v)))
        .unwrap();
    rt.fence_submit(ADMIN, FenceStep::Activate).unwrap();
    let before = rt.verify_audit().unwrap();
    let fail = rt.journal_fail_appends();
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.admit_incarnation(ADMIN, Carrier::Lease, 1),
        Err(Refusal::JournalFault)
    );
    fail.store(false, Ordering::SeqCst);
    rt.fence_view(ADMIN).unwrap();
    // The failure's record and the rejection's.
    assert_eq!(rt.verify_audit().unwrap(), before + 2);
}

/// ADR 0010: a start that cannot write the record of a logged step does not
/// open, and a later start writes it.
#[test]
fn a_start_that_cannot_record_a_logged_fence_step_does_not_open() {
    let cfg = || setup(Profile::Hardened, FencingMode::Infrastructure);
    let (e, rt) = restored(Some(cfg()));
    rt.journal_fail_appends().store(true, Ordering::SeqCst);
    assert_eq!(
        rt.fence_submit(ADMIN, FenceStep::Item1With(&Fake)).err(),
        Some(Refusal::JournalFault)
    );
    drop(rt);
    // Without the marker the start's first owed write is the replay.
    std::fs::remove_file(e.dir.path().join("journal.fault")).unwrap();
    let mut failing = e.cfg(Some(cfg()));
    failing.fail_appends_after_start = true;
    assert_eq!(Runtime::open(failing).err(), Some(Refusal::JournalFault));
    let part = crate::fencing::FenceEvent::Step { tag: 8 };
    let (action, _, detail) = part.audit_parts();
    let recorded = || {
        let mut found = 0;
        crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                found += usize::from((r.action, r.detail) == (action as u8, detail));
            }
            Ok(())
        })
        .unwrap();
        found
    };
    assert_eq!(recorded(), 0);
    Runtime::open(e.cfg(Some(cfg()))).unwrap();
    assert_eq!(recorded(), 1);
}
