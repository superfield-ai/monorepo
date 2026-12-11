//! Library tests of the writer fencing state machine (ADR 0010, ADR 0025):
//! every state transition, every kind of evidence, forged and expired and
//! wrong-instance evidence, restart in every state, and replay of old
//! approvals, leases and share envelopes after activation. Evidence tier:
//! advisory. The two-process run is `tests/fencing_process.rs`.

use super::*;
use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

const STORE: [u8; 16] = [1; 16];
const A: [u8; 16] = [0xaa; 16];
const B: [u8; 16] = [0xbb; 16];
const NONCE: [u8; 16] = [5; 16];
const T0: u64 = 1_000_000;
const LIFETIME: u64 = 900;

fn infra() -> FenceSigner {
    FenceSigner::from_seed(&[11; 32], [11; 16]).unwrap()
}

fn rogue() -> FenceSigner {
    FenceSigner::from_seed(&[12; 32], [11; 16]).unwrap()
}

fn ops() -> Vec<FenceSigner> {
    (0..3u8)
        .map(|i| FenceSigner::from_seed(&[20 + i; 32], [20 + i; 16]).unwrap())
        .collect()
}

fn req() -> Request {
    Request {
        store_id: STORE,
        old_instance: A,
        new_instance: B,
        new_incarnation: 2,
        nonce: NONCE,
    }
}

fn cfg(mode: FencingMode, profile: Profile) -> FenceConfig {
    FenceConfig::new(
        profile,
        mode,
        vec![infra().pinned()],
        Roster {
            keys: ops().iter().map(FenceSigner::pinned).collect(),
            threshold: 2,
        },
        LIFETIME,
    )
}

fn dir() -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("fnc-")
        .tempdir_in(&base)
        .unwrap()
}

/// A backend that records its calls and can be told to fail one part.
#[derive(Default)]
struct Fake {
    calls: RefCell<Vec<&'static str>>,
    fail: RefCell<Option<&'static str>>,
}

impl Fake {
    fn step(&self, name: &'static str) -> Result<(), String> {
        if *self.fail.borrow() == Some(name) {
            return Err(format!("{name} failed"));
        }
        self.calls.borrow_mut().push(name);
        Ok(())
    }
}

impl Item1Backend for Fake {
    fn revoke_seal(&self, _: [u8; 16]) -> Result<(), String> {
        self.step("seal")
    }
    fn disable_providers(&self, _: [u8; 16]) -> Result<(), String> {
        self.step("providers")
    }
    fn remove_gateway(&self, _: [u8; 16]) -> Result<(), String> {
        self.step("gateway")
    }
    fn record_incarnation(&self, _: &Request) -> Result<(), String> {
        self.step("incarnation")
    }
}

fn fenced(d: &Path, mode: FencingMode, profile: Profile) -> Fence {
    let mut f = Fence::request(d, cfg(mode, profile), req(), T0).unwrap();
    f.fence(T0).unwrap();
    f
}

fn term(subject: Subject, at: u64, not_after: u64) -> SignedTermination {
    infra().sign_termination(Termination {
        subject,
        terminated_at: at,
        not_after,
        key_id: [0; 16],
    })
}

fn att(subject: Subject, signers: &[usize], not_after: u64) -> SignedAttestation {
    let record = Attestation {
        subject,
        attested_at: T0,
        not_after,
    };
    let o = ops();
    SignedAttestation {
        signatures: signers
            .iter()
            .map(|i| o[*i].sign_attestation(&record))
            .collect(),
        record,
    }
}

fn exc(subject: Subject, signers: &[usize], end: &str) -> SignedException {
    let record = Exception {
        subject,
        signed_at: T0,
        not_after: T0 + 600,
        end_condition: end.into(),
    };
    let o = ops();
    SignedException {
        signatures: signers
            .iter()
            .map(|i| o[*i].sign_exception(&record))
            .collect(),
        record,
    }
}

fn subj() -> Subject {
    Subject::of(&req())
}

fn all_item1(f: &mut Fence, now: u64) {
    f.run_item1(&Fake::default(), now).unwrap();
}

fn refused(r: Result<(), FenceError>) -> EvidenceRefusal {
    match r {
        Err(FenceError::Evidence(w)) => w,
        other => panic!("expected an evidence refusal, got {other:?}"),
    }
}

// ---- no evidence: stays fenced, says why, no timeout ---------------------------

#[test]
fn without_evidence_it_stays_fenced_and_says_why_with_no_timeout() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    assert_eq!(f.state(), FenceState::Fenced);
    for years in [0u64, 1, 10] {
        let now = T0 + years * 365 * 86_400;
        let want = vec![
            Blocker::Item1(Item1Part::SealRevoked),
            Blocker::Item1(Item1Part::ProvidersDisabled),
            Blocker::Item1(Item1Part::GatewayRemoved),
            Blocker::Item1(Item1Part::IncarnationRecorded),
            Blocker::Item2,
        ];
        assert_eq!(f.verify(now), Err(FenceError::Blocked(want.clone())));
        assert_eq!(f.activate(now), Err(FenceError::Blocked(want.clone())));
        assert_eq!(f.report().blocked, want);
        assert_eq!(f.admit(Carrier::Connection, 2), Err(Admit::StillFenced));
        assert_eq!(f.admit(Carrier::Connection, 1), Err(Admit::StillFenced));
    }
    assert_eq!(f.state(), FenceState::Fenced);
    assert_eq!(f.report().tier, "local two-process");
    assert!(f.report().not_proven.contains(&"separate machines"));
}

#[test]
fn item1_alone_and_item2_alone_are_not_enough() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    f.record_infrastructure(&term(subj(), T0, T0 + 600), T0)
        .unwrap();
    assert_eq!(
        f.verify(T0),
        Err(FenceError::Blocked(vec![
            Blocker::Item1(Item1Part::SealRevoked),
            Blocker::Item1(Item1Part::ProvidersDisabled),
            Blocker::Item1(Item1Part::GatewayRemoved),
            Blocker::Item1(Item1Part::IncarnationRecorded),
        ]))
    );
    let d2 = dir();
    let mut g = fenced(d2.path(), FencingMode::Infrastructure, Profile::Development);
    all_item1(&mut g, T0);
    assert_eq!(g.verify(T0), Err(FenceError::Blocked(vec![Blocker::Item2])));
}

#[test]
fn steps_out_of_order_are_refused() {
    let d = dir();
    let mut f = Fence::request(
        d.path(),
        cfg(FencingMode::Infrastructure, Profile::Development),
        req(),
        T0,
    )
    .unwrap();
    assert_eq!(f.state(), FenceState::Requested);
    assert!(f.run_item1(&Fake::default(), T0).is_err());
    assert!(f.record_expiry_wait(T0).is_err());
    assert!(f.verify(T0).is_err());
    assert!(f.activate(T0).is_err());
    f.fence(T0).unwrap();
    assert!(f.fence(T0).is_err());
    assert_eq!(
        Fence::request(
            d.path(),
            cfg(FencingMode::Infrastructure, Profile::Development),
            req(),
            T0
        )
        .err(),
        Some(FenceError::Exists)
    );
}

// ---- item 1 ---------------------------------------------------------------------

#[test]
fn item1_parts_are_recorded_only_after_the_backend_did_them() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    let b = Fake::default();
    *b.fail.borrow_mut() = Some("gateway");
    assert!(matches!(f.run_item1(&b, T0), Err(FenceError::Backend(_))));
    let r = f.report();
    assert_eq!(
        r.item1.iter().map(|x| x.1).collect::<Vec<_>>(),
        vec![true, true, false, false]
    );
    // A retry does the missing parts only.
    *b.fail.borrow_mut() = None;
    b.calls.borrow_mut().clear();
    f.run_item1(&b, T0 + 1).unwrap();
    assert_eq!(*b.calls.borrow(), vec!["gateway", "incarnation"]);
    assert!(f.report().item1.iter().all(|x| x.1));
}

// ---- item 2, infrastructure -----------------------------------------------------

#[test]
fn a_valid_infrastructure_record_is_accepted_and_recorded() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    f.record_infrastructure(&term(subj(), T0, T0 + 600), T0 + 5)
        .unwrap();
    assert_eq!(f.report().item2, Some(EvidenceKind::InfrastructureRecord));
    let ev = f.take_events();
    assert!(ev.contains(&FenceEvent::EvidenceAccepted {
        kind: EvidenceKind::InfrastructureRecord
    }));
}

#[test]
fn forged_expired_and_wrong_instance_infrastructure_records_are_refused() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    let other_inst = Subject {
        old_instance: [0xcc; 16],
        ..subj()
    };
    let other_inc = Subject {
        new_incarnation: 3,
        ..subj()
    };
    let other_nonce = Subject {
        nonce: [6; 16],
        ..subj()
    };
    let other_store = Subject {
        store_id: [9; 16],
        ..subj()
    };

    // Signed by a key that is not pinned (same key id, other key bytes).
    assert_eq!(
        refused(f.record_infrastructure(
            &rogue().sign_termination(term(subj(), T0, T0 + 600).record),
            T0
        )),
        EvidenceRefusal::BadSignature
    );
    // A key id nobody pinned.
    let mut stranger = term(subj(), T0, T0 + 600);
    stranger.record.key_id = [99; 16];
    assert_eq!(
        refused(f.record_infrastructure(&stranger, T0)),
        EvidenceRefusal::UnpinnedKey
    );
    // A tampered field under a genuine signature.
    let mut tampered = term(subj(), T0, T0 + 600);
    tampered.record.not_after += 1;
    assert_eq!(
        refused(f.record_infrastructure(&tampered, T0)),
        EvidenceRefusal::BadSignature
    );
    // Genuinely signed, but for another instance, incarnation, request or store.
    assert_eq!(
        refused(f.record_infrastructure(&term(other_inst, T0, T0 + 600), T0)),
        EvidenceRefusal::WrongInstance
    );
    assert_eq!(
        refused(f.record_infrastructure(&term(other_inc, T0, T0 + 600), T0)),
        EvidenceRefusal::WrongIncarnation
    );
    assert_eq!(
        refused(f.record_infrastructure(&term(other_nonce, T0, T0 + 600), T0)),
        EvidenceRefusal::WrongRequest
    );
    assert_eq!(
        refused(f.record_infrastructure(&term(other_store, T0, T0 + 600), T0)),
        EvidenceRefusal::WrongStore
    );
    // Expired, not yet valid, and a validity window that is too long.
    assert_eq!(
        refused(f.record_infrastructure(&term(subj(), T0, T0 + 600), T0 + 601)),
        EvidenceRefusal::Expired
    );
    assert_eq!(
        refused(f.record_infrastructure(&term(subj(), T0 + 1000, T0 + 1500), T0)),
        EvidenceRefusal::NotYetValid
    );
    assert_eq!(
        refused(f.record_infrastructure(&term(subj(), T0, T0 + MAX_VALIDITY_SECS + 1), T0)),
        EvidenceRefusal::ValidityTooLong
    );
    assert_eq!(f.report().item2, None);
    assert_eq!(f.state(), FenceState::Fenced);
    let refusals = f
        .take_events()
        .into_iter()
        .filter(|e| matches!(e, FenceEvent::EvidenceRefused { .. }))
        .count();
    assert_eq!(refusals, 10);
}

// ---- item 2, manual attestation -------------------------------------------------

#[test]
fn a_quorum_attestation_is_accepted_only_when_the_manifest_says_manual() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    assert_eq!(
        refused(f.record_manual_attestation(&att(subj(), &[0, 1], T0 + 600), T0)),
        EvidenceRefusal::NotManual
    );
    let d2 = dir();
    let mut g = fenced(d2.path(), FencingMode::Manual, Profile::Development);
    g.record_manual_attestation(&att(subj(), &[0, 1], T0 + 600), T0)
        .unwrap();
    assert_eq!(g.report().item2, Some(EvidenceKind::ManualAttestation));
}

#[test]
fn forged_expired_and_wrong_instance_attestations_are_refused() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Manual, Profile::Development);
    // One signer is below the threshold of two. The same signer twice is one.
    assert_eq!(
        refused(f.record_manual_attestation(&att(subj(), &[0], T0 + 600), T0)),
        EvidenceRefusal::BelowThreshold
    );
    assert_eq!(
        refused(f.record_manual_attestation(&att(subj(), &[1, 1], T0 + 600), T0)),
        EvidenceRefusal::BelowThreshold
    );
    // A signature that does not cover these fields counts for nothing.
    let mut forged = att(subj(), &[0, 1], T0 + 600);
    forged.record.not_after += 5;
    assert_eq!(
        refused(f.record_manual_attestation(&forged, T0)),
        EvidenceRefusal::BelowThreshold
    );
    // Two signatures, one by an operator who is not on the roster.
    let outsider = FenceSigner::from_seed(&[77; 32], [77; 16]).unwrap();
    let mut mixed = att(subj(), &[0], T0 + 600);
    mixed
        .signatures
        .push(outsider.sign_attestation(&mixed.record));
    assert_eq!(
        refused(f.record_manual_attestation(&mixed, T0)),
        EvidenceRefusal::BelowThreshold
    );
    // Genuine quorum, wrong instance, and expired.
    let other = Subject {
        old_instance: [0xcc; 16],
        ..subj()
    };
    assert_eq!(
        refused(f.record_manual_attestation(&att(other, &[0, 1], T0 + 600), T0)),
        EvidenceRefusal::WrongInstance
    );
    assert_eq!(
        refused(f.record_manual_attestation(&att(subj(), &[0, 1], T0 + 600), T0 + 601)),
        EvidenceRefusal::Expired
    );
    assert_eq!(f.report().item2, None);
}

// ---- item 2, expiry wait --------------------------------------------------------

#[test]
fn the_expiry_wait_needs_item1_and_the_full_lifetime() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    assert_eq!(
        refused(f.record_expiry_wait(T0 + 100_000)),
        EvidenceRefusal::Item1Incomplete
    );
    all_item1(&mut f, T0 + 10);
    assert_eq!(
        refused(f.record_expiry_wait(T0 + 10 + LIFETIME - 1)),
        EvidenceRefusal::WaitNotElapsed
    );
    assert_eq!(f.report().item2, None);
    f.record_expiry_wait(T0 + 10 + LIFETIME).unwrap();
    assert_eq!(f.report().item2, Some(EvidenceKind::ExpiryWait));
    f.verify(T0 + 10 + LIFETIME).unwrap();
}

#[test]
fn a_clock_that_goes_backwards_is_refused() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    all_item1(&mut f, T0 + 5000);
    assert_eq!(f.record_expiry_wait(T0), Err(FenceError::ClockRegressed));
}

// ---- the whole path, and the old incarnation ------------------------------------

fn activate_all(d: &Path) -> Fence {
    let mut f = fenced(d, FencingMode::Infrastructure, Profile::Hardened);
    all_item1(&mut f, T0);
    f.record_infrastructure(&term(subj(), T0, T0 + 600), T0)
        .unwrap();
    f.verify(T0).unwrap();
    assert_eq!(f.state(), FenceState::Verified);
    assert_eq!(f.activate(T0 + 1), Ok(2));
    f
}

#[test]
fn after_activation_anything_with_the_old_incarnation_is_rejected() {
    let d = dir();
    let mut f = activate_all(d.path());
    assert_eq!(f.state(), FenceState::Activated);
    for c in [
        Carrier::Connection,
        Carrier::Approval,
        Carrier::ShareEnvelope,
        Carrier::Lease,
        Carrier::AuditRecord,
    ] {
        assert_eq!(f.admit(c, 1), Err(Admit::OldIncarnation), "{c:?}");
        assert_eq!(f.admit(c, 3), Err(Admit::OldIncarnation), "{c:?}");
        assert_eq!(f.admit(c, 2), Ok(()), "{c:?}");
    }
    let rejected = f
        .take_events()
        .into_iter()
        .filter(|e| matches!(e, FenceEvent::OldIncarnationRejected { .. }))
        .count();
    assert_eq!(rejected, 10);
}

#[test]
fn old_incarnation_replay_is_still_rejected_after_a_restart() {
    let d = dir();
    drop(activate_all(d.path()));
    let mut f = Fence::open(
        d.path(),
        cfg(FencingMode::Infrastructure, Profile::Hardened),
    )
    .unwrap()
    .unwrap();
    assert_eq!(f.state(), FenceState::Activated);
    assert_eq!(f.admit(Carrier::Approval, 1), Err(Admit::OldIncarnation));
    assert_eq!(
        f.admit(Carrier::ShareEnvelope, 1),
        Err(Admit::OldIncarnation)
    );
    assert_eq!(f.admit(Carrier::Lease, 1), Err(Admit::OldIncarnation));
    assert_eq!(f.admit(Carrier::Lease, 2), Ok(()));
}

#[test]
fn audit_parts_name_distinct_actions_and_never_a_key() {
    let a = FenceEvent::UnfencedActivation { end: [4; 32] }.audit_parts();
    assert_eq!(a.0 as u8, 62);
    assert_eq!(a.1, crate::audit::OUTCOME_ALLOWED_DEVELOPMENT_RESET);
    let r = FenceEvent::EvidenceRefused {
        kind: EvidenceKind::ExpiryWait,
        why: EvidenceRefusal::Expired,
        record: 3,
    }
    .audit_parts();
    assert_eq!(
        (r.0 as u8, r.1),
        (
            61,
            OUTCOME_DENIED_BASE + 80 + EvidenceRefusal::Expired as u16
        )
    );
    assert_eq!(
        FenceEvent::OldIncarnationRejected {
            carrier: Carrier::Lease,
            record: 4
        }
        .audit_parts()
        .0 as u8,
        63
    );
    assert_eq!(FenceEvent::Step { tag: 4 }.audit_parts().0 as u8, 60);
}

#[test]
fn refusals_and_rejections_stay_in_the_log_each_with_a_detail_of_its_own() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    for _ in 0..2 {
        refused(f.record_expiry_wait(T0));
    }
    let mut raised = f.take_events();
    raised.retain(|e| matches!(e, FenceEvent::EvidenceRefused { .. }));
    drop(f);
    let mut f = reopen(d.path());
    all_item1(&mut f, T0);
    f.record_infrastructure(&term(subj(), T0, T0 + 600), T0)
        .unwrap();
    f.verify(T0).unwrap();
    f.activate(T0).unwrap();
    drop(f);
    let mut f = reopen(d.path());
    f.take_events();
    for _ in 0..2 {
        assert_eq!(f.admit(Carrier::Approval, 1), Err(Admit::OldIncarnation));
    }
    let rejected = f.take_events();
    drop(f);
    let logged = reopen(d.path()).logged_events().to_vec();
    let kept: Vec<_> = raised.into_iter().chain(rejected).collect();
    assert_eq!(kept.len(), 4);
    for e in &kept {
        assert!(logged.contains(e), "{e:?} is not in {logged:?}");
    }
    let details: std::collections::HashSet<[u8; 32]> =
        kept.iter().map(|e| e.audit_parts().2).collect();
    assert_eq!(details.len(), 4);
}

// ---- unfenced_activation --------------------------------------------------------

#[test]
fn unfenced_activation_is_audited_with_its_end_condition() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    all_item1(&mut f, T0);
    let end = "host A is confirmed powered off by the datacentre ticket";
    assert_eq!(
        f.activate_unfenced(&exc(subj(), &[0, 2], end), T0 + 1),
        Ok(2)
    );
    assert_eq!(f.state(), FenceState::Activated);
    assert_eq!(f.report().unfenced_end_condition.as_deref(), Some(end));
    let ev = f.take_events();
    let want: [u8; 32] = Sha256::digest(end.as_bytes()).into();
    assert!(ev.contains(&FenceEvent::UnfencedActivation { end: want }));
    assert_eq!(f.admit(Carrier::Lease, 1), Err(Admit::OldIncarnation));
    // The window survives a restart.
    drop(f);
    let g = Fence::open(
        d.path(),
        cfg(FencingMode::Infrastructure, Profile::Development),
    )
    .unwrap()
    .unwrap();
    assert_eq!(g.report().unfenced_end_condition.as_deref(), Some(end));
}

#[test]
fn unfenced_activation_is_refused_in_the_hardened_profile() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Hardened);
    all_item1(&mut f, T0);
    assert_eq!(
        f.activate_unfenced(&exc(subj(), &[0, 1], "end"), T0),
        Err(FenceError::HardenedRefusesUnfenced)
    );
    assert_eq!(f.state(), FenceState::Fenced);
}

#[test]
fn a_bad_unfenced_exception_is_refused() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    let e = |r: Result<u64, FenceError>| match r {
        Err(FenceError::Evidence(w)) => w,
        other => panic!("{other:?}"),
    };
    // Item 1 is not done: the exception replaces item 2 only.
    assert_eq!(
        e(f.activate_unfenced(&exc(subj(), &[0, 1], "end"), T0)),
        EvidenceRefusal::Item1Incomplete
    );
    all_item1(&mut f, T0);
    assert_eq!(
        e(f.activate_unfenced(&exc(subj(), &[0], "end"), T0)),
        EvidenceRefusal::BelowThreshold
    );
    assert_eq!(
        e(f.activate_unfenced(&exc(subj(), &[0, 1], ""), T0)),
        EvidenceRefusal::EndConditionInvalid
    );
    let other = Subject {
        old_instance: [3; 16],
        ..subj()
    };
    assert_eq!(
        e(f.activate_unfenced(&exc(other, &[0, 1], "end"), T0)),
        EvidenceRefusal::WrongInstance
    );
    // An attestation is not an exception: another domain, so no quorum.
    let a = att(subj(), &[0, 1], T0 + 600);
    let mut swapped = exc(subj(), &[], "end");
    swapped.signatures = a.signatures;
    assert_eq!(
        e(f.activate_unfenced(&swapped, T0)),
        EvidenceRefusal::BelowThreshold
    );
    assert_eq!(f.state(), FenceState::Fenced);
}

// ---- restart in each state ------------------------------------------------------

fn reopen(d: &Path) -> Fence {
    Fence::open(d, cfg(FencingMode::Infrastructure, Profile::Development))
        .unwrap()
        .unwrap()
}

#[test]
fn restart_in_each_state_keeps_the_state_and_the_evidence() {
    let d = dir();
    let p = d.path();
    assert!(
        Fence::open(p, cfg(FencingMode::Infrastructure, Profile::Development))
            .unwrap()
            .is_none()
    );

    drop(
        Fence::request(
            p,
            cfg(FencingMode::Infrastructure, Profile::Development),
            req(),
            T0,
        )
        .unwrap(),
    );
    let mut f = reopen(p);
    assert_eq!(f.state(), FenceState::Requested);
    assert_eq!(f.request_info(), req());
    f.fence(T0).unwrap();
    drop(f);

    let mut f = reopen(p);
    assert_eq!(f.state(), FenceState::Fenced);
    let b = Fake::default();
    *b.fail.borrow_mut() = Some("gateway");
    assert!(f.run_item1(&b, T0).is_err());
    drop(f);

    // Partial item 1 survives, and the machine is still fenced and blocked.
    let mut f = reopen(p);
    assert_eq!(f.state(), FenceState::Fenced);
    assert_eq!(
        f.report().blocked,
        vec![
            Blocker::Item1(Item1Part::GatewayRemoved),
            Blocker::Item1(Item1Part::IncarnationRecorded),
            Blocker::Item2
        ]
    );
    all_item1(&mut f, T0);
    drop(f);

    let mut f = reopen(p);
    assert_eq!(f.report().blocked, vec![Blocker::Item2]);
    f.record_infrastructure(&term(subj(), T0, T0 + 600), T0)
        .unwrap();
    drop(f);

    let mut f = reopen(p);
    assert_eq!(f.report().item2, Some(EvidenceKind::InfrastructureRecord));
    f.verify(T0).unwrap();
    drop(f);

    let mut f = reopen(p);
    assert_eq!(f.state(), FenceState::Verified);
    assert_eq!(f.admit(Carrier::Connection, 2), Err(Admit::StillFenced));
    assert_eq!(f.activate(T0), Ok(2));
    drop(f);

    let mut f = reopen(p);
    assert_eq!(f.state(), FenceState::Activated);
    assert_eq!(f.admit(Carrier::Connection, 2), Ok(()));
}

#[test]
fn a_torn_final_record_is_ignored_and_damage_elsewhere_fails_closed() {
    let d = dir();
    let p = d.path();
    let mut f = fenced(p, FencingMode::Infrastructure, Profile::Development);
    all_item1(&mut f, T0);
    drop(f);
    let path = p.join(LOG_FILE);
    let good = fs::read(&path).unwrap();

    // Cut mid-record: the last part was never acknowledged, so it is not there.
    fs::write(&path, &good[..good.len() - 10]).unwrap();
    let mut f = reopen(p);
    assert_eq!(f.report().item1.iter().filter(|x| x.1).count(), 3);
    // The next record follows the last good one.
    f.run_item1(&Fake::default(), T0).unwrap();
    drop(f);
    assert!(reopen(p).report().item1.iter().all(|x| x.1));

    // A flipped byte inside an early record is damage, not a torn write.
    let mut bad = fs::read(&path).unwrap();
    bad[20] ^= 1;
    fs::write(&path, &bad).unwrap();
    assert_eq!(
        Fence::open(p, cfg(FencingMode::Infrastructure, Profile::Development)).err(),
        Some(FenceError::Corrupt)
    );
    // A deleted record breaks the chain.
    let mut cut = good.clone();
    let first = 4 + u32::from_be_bytes(cut[..4].try_into().unwrap()) as usize + 32;
    cut.drain(..first);
    fs::write(&path, &cut).unwrap();
    assert!(Fence::open(p, cfg(FencingMode::Infrastructure, Profile::Development)).is_err());
}

#[test]
fn the_log_is_private_and_holds_no_key_or_signature() {
    let d = dir();
    let mut f = fenced(d.path(), FencingMode::Infrastructure, Profile::Development);
    let t = term(subj(), T0, T0 + 600);
    f.record_infrastructure(&t, T0).unwrap();
    let path = d.path().join(LOG_FILE);
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    let raw = fs::read(&path).unwrap();
    assert!(!raw.windows(64).any(|w| w == t.signature));
}

#[test]
fn a_request_needs_a_new_incarnation_and_a_different_instance() {
    let d = dir();
    let c = || cfg(FencingMode::Infrastructure, Profile::Development);
    let mut r = req();
    r.new_incarnation = 1;
    assert_eq!(
        Fence::request(d.path(), c(), r, T0).err(),
        Some(FenceError::Config)
    );
    let mut r = req();
    r.new_instance = r.old_instance;
    assert_eq!(
        Fence::request(d.path(), c(), r, T0).err(),
        Some(FenceError::Config)
    );
    let mut bad = c();
    bad.quorum.threshold = 0;
    assert_eq!(
        Fence::request(d.path(), bad, req(), T0).err(),
        Some(FenceError::Config)
    );
}

// ---- item 1 against the real seal service ---------------------------------------

#[test]
fn local_item1_revokes_the_old_binding_and_registers_the_new_incarnation() {
    use crate::operator_seal::{spawn, SealService};
    let root = dir();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let svc_dir = root.path().join("svc");
    let sock = root.path().join("s.sock");
    let svc = SealService::open_or_create(&svc_dir).unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let handle = spawn(Arc::new(svc), &sock, uid).unwrap();
    let old = OperatorSeal::connect_unix(&sock, A, unsafe { libc::getuid() }).unwrap();
    old.register(STORE, 1).unwrap();

    let local = LocalItem1 {
        seal_peer: crate::operator_seal::SealPeer::own(),
        seal_socket: sock.clone(),
        provider_dir: root.path().join("prov"),
        gateway_dir: root.path().join("gw"),
    };
    fs::create_dir(&local.provider_dir).unwrap();
    fs::create_dir(&local.gateway_dir).unwrap();
    let fdir = root.path().join("fence");
    fs::create_dir(&fdir).unwrap();
    let mut f = fenced(&fdir, FencingMode::Infrastructure, Profile::Development);
    f.run_item1(&local, T0).unwrap();
    assert!(f.report().item1.iter().all(|x| x.1));

    // A can no longer wrap. B is registered at the new incarnation.
    let b = Binding {
        store_id: STORE,
        store_incarnation: 1,
        key_id: [0; 16],
        epoch: old.epoch(),
        config_digest: old.config_digest(),
    };
    assert_eq!(old.seal(&[1], &b), Err(SealError::AuthorizationDenied));
    let new = OperatorSeal::connect_unix(&sock, B, unsafe { libc::getuid() }).unwrap();
    let nb = Binding {
        store_incarnation: 2,
        ..b
    };
    assert!(new.seal(&[1], &nb).is_ok());
    assert!(
        new.seal(&[1], &b).is_err(),
        "B is not bound to the old life"
    );
    assert!(local
        .provider_dir
        .join(format!("{}.disabled", hex(&A)))
        .exists());
    assert!(local
        .gateway_dir
        .join(format!("{}.removed", hex(&A)))
        .exists());
    handle.stop();
}

// ---- defeat run -----------------------------------------------------------------

#[cfg(feature = "test-defeat-fencing-evidence")]
mod defeat {
    use super::*;

    /// With the evidence check off, activation needs no evidence at all. The
    /// refusal tests above fail against this build: each asserts the refusal
    /// this run removes.
    #[test]
    fn defeat_run_activating_without_evidence_succeeds() {
        let d = dir();
        let mut c = cfg(FencingMode::Infrastructure, Profile::Development);
        c.defeat_evidence_check = true;
        let mut f = Fence::request(d.path(), c, req(), T0).unwrap();
        f.fence(T0).unwrap();
        f.verify(T0).unwrap();
        assert_eq!(f.activate(T0), Ok(2));
        assert_eq!(f.state(), FenceState::Activated);
    }

    #[test]
    fn defeat_run_accepts_forged_evidence() {
        let d = dir();
        let mut c = cfg(FencingMode::Infrastructure, Profile::Development);
        c.defeat_evidence_check = true;
        let mut f = Fence::request(d.path(), c, req(), T0).unwrap();
        f.fence(T0).unwrap();
        let wrong = Subject {
            old_instance: [0xcc; 16],
            ..subj()
        };
        let mut forged = term(wrong, T0, T0 + 600);
        forged.signature = [0; 64];
        assert_eq!(f.record_infrastructure(&forged, T0 + 9999), Ok(()));
        assert_eq!(
            f.record_manual_attestation(&att(subj(), &[], 0), T0 + 9999),
            Ok(())
        );
    }
}

/// Review of 11 December 2026, finding F5: one key pinned under two key ids
/// is one signer, so it cannot meet a threshold of two alone.
#[test]
fn one_key_under_two_ids_counts_once_toward_the_quorum() {
    let a = FenceSigner::from_seed(&[30; 32], [30; 16]).unwrap();
    let mut alias = a.pinned();
    alias.key_id = [31; 16];
    let roster = Roster {
        keys: vec![a.pinned(), alias],
        threshold: 2,
    };
    let body = b"body";
    let sig = a.sign(b"domain", body);
    let sigs = [([30; 16], sig), ([31; 16], sig)];
    assert_eq!(quorum_count(&roster, b"domain", body, &sigs), 1);
    let b = &ops()[0];
    let roster = Roster {
        keys: vec![a.pinned(), b.pinned()],
        threshold: 2,
    };
    let sigs = [
        ([30; 16], sig),
        (b.pinned().key_id, b.sign(b"domain", body)),
    ];
    assert_eq!(quorum_count(&roster, b"domain", body, &sigs), 2);
}
