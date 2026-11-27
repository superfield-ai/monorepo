//! The vault half of the manual rotation job: a staged candidate that is never
//! issued, one atomic activation, erasure after a confirmed retire, and every
//! crash boundary between them (ADR 0007, ADR 0005).
//!
//! Honest scope: a LOCAL FIXTURE PROVIDER, no real provider, one host UID. A
//! crash is a dropped `Runtime` over the same files (plus, for the window
//! between the journal record and the vault file's install, the two files the
//! window leaves, built by hand as `custody_tests.rs` does). It is not a
//! process kill or a power cut. "Issued" is read with the real
//! `release_to_broker`, the path a broker takes to get a root.

use std::sync::atomic::AtomicU8;

use super::*;
use crate::vault::{EntryState, VAULT_FILE};

const NEW: &[u8] = CANDIDATE_SECRET;

/// A test store with no mandatory log source, so a session may activate.
fn envr() -> Env {
    let mut e = env();
    e.sources = false;
    e
}

static SESSION: AtomicU8 = AtomicU8::new(1);

/// The bytes `release_to_broker` gives for `KEY` now, in a new session.
fn issued(e: &Env, rt: &Runtime) -> Result<Vec<u8>, Refusal> {
    let n = SESSION.fetch_add(1, Ordering::SeqCst);
    assert!(n < 140, "too many sessions for the test ids");
    let ids = SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    };
    let mut req = crate::policy::tests::request();
    req.upstream_lifetime_secs = None;
    req.local_lifetime_secs = 60;
    let now = e.time.load(Ordering::SeqCst);
    let id = rt.prepare_session(APP, ids, req)?;
    rt.bind_session(
        APP,
        id,
        Evidence {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            service_id: [n; 16],
            digest: [n + 7; 32],
            observed_at: now,
        },
    )?;
    let secret = rt.release_to_broker(
        BROKER_A,
        id,
        BrokerRequest {
            path: KEY.into(),
            destination: Some("api.example".into()),
            scopes: BTreeSet::new(),
        },
        Liveness {
            incarnation_id: [n + 100; 16],
            observed_at: now,
        },
    )?;
    Ok(secret.expose().to_vec())
}

fn states(rt: &Runtime) -> Vec<(u64, EntryState)> {
    rt.inspect_secret(ADMIN, KEY)
        .unwrap()
        .iter()
        .map(|i| (i.version, i.state))
        .collect()
}

/// Drives `job` through the steps in `steps` with the fixture.
fn walk(rt: &Runtime, fake: &Fake, job: [u8; 16], steps: &[RotationStep]) {
    for s in steps {
        step(rt, fake, job, *s).unwrap();
    }
}

fn ready_to_activate(e: &Env) -> (Runtime, Fake, [u8; 16]) {
    let rt = stocked(e);
    let fake = Fake::new();
    let job = start(&rt);
    walk(
        &rt,
        &fake,
        job,
        &[RotationStep::Stage, RotationStep::Canary],
    );
    (rt, fake, job)
}

// ---- the happy path: what is issued at each step ---------------------------------

#[test]
fn issuance_follows_the_vault_flip_and_the_old_key_goes_only_after_a_confirmed_retire() {
    let e = envr();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);

    // Staged: the candidate is sealed in the vault and never issued.
    let v = step(&rt, &fake, job, RotationStep::Stage).unwrap();
    assert_eq!((v.issued_version, v.old_retiring), (1, false));
    assert_eq!(
        states(&rt),
        [(1, EntryState::Active), (2, EntryState::Candidate)]
    );
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);
    // No release or open path reaches a candidate.
    {
        let g = rt.inner.lock().unwrap();
        let vault = g.vault.as_ref().unwrap();
        let cand = vault.candidate_of(KEY).expect("a candidate");
        assert!(g
            .seal
            .as_ref()
            .is_some_and(|s| matches!(vault.open_entry(s, cand), Err(VaultFault::NoSuchSecret))));
        assert_eq!(vault.latest_active(KEY).unwrap().version, 1);
    }
    step(&rt, &fake, job, RotationStep::Canary).unwrap();
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);

    // Activated: the new bytes are issued and the old key is kept, retiring.
    let v = step(&rt, &fake, job, RotationStep::Activate).unwrap();
    assert!(v.activated);
    assert_eq!((v.issued_version, v.old_retiring), (2, true));
    assert_eq!(
        states(&rt),
        [(1, EntryState::Retiring), (2, EntryState::Active)]
    );
    assert_eq!(issued(&e, &rt).unwrap(), NEW);

    // A retire that is only pending leaves the old entry retiring.
    *fake.retire_old.lock().unwrap() = RevokeOutcome::Pending;
    let v = step(&rt, &fake, job, RotationStep::Retire).unwrap();
    assert_eq!(v.state, RotationState::Retiring);
    assert!(v.old_retiring && !v.rotated);
    assert_eq!(states(&rt)[0], (1, EntryState::Retiring));
    assert_eq!(issued(&e, &rt).unwrap(), NEW);
    // So does one that is unsupported or failed (the job stays `retiring`, the
    // old key stays and is reported as retiring).
    *fake.retire_old.lock().unwrap() = RevokeOutcome::Failed;
    let v = step(&rt, &fake, job, RotationStep::Retire).unwrap();
    assert_eq!(v.state, RotationState::Retiring);
    assert!(v.old_retiring && v.activated);
    assert_eq!(states(&rt)[0], (1, EntryState::Retiring));
    // The operator's way out of a retirement that never confirms.
    rt.retire_secret(ADMIN, KEY, 1).unwrap();
    assert_eq!(states(&rt)[0], (1, EntryState::Retired));
}

#[test]
fn a_confirmed_retire_erases_the_old_key_and_leaves_the_new_version_issued() {
    let e = envr();
    let (rt, fake, job) = ready_to_activate(&e);
    walk(&rt, &fake, job, &[RotationStep::Activate]);
    let v = step(&rt, &fake, job, RotationStep::Retire).unwrap();
    assert!(v.rotated && !v.old_retiring);
    assert_eq!(v.issued_version, 2);
    assert_eq!(
        states(&rt),
        [(1, EntryState::Retired), (2, EntryState::Active)]
    );
    assert_eq!(issued(&e, &rt).unwrap(), NEW);
    // The retired version holds no key: a restart still issues the new one.
    rt.shutdown_clean().unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(issued(&e, &rt).unwrap(), NEW);
    assert_eq!(
        states(&rt),
        [(1, EntryState::Retired), (2, EntryState::Active)]
    );
}

#[test]
fn the_next_rotation_after_a_complete_one_stages_version_three() {
    let e = envr();
    let (rt, fake, job) = ready_to_activate(&e);
    walk(
        &rt,
        &fake,
        job,
        &[RotationStep::Activate, RotationStep::Retire],
    );
    let again = start(&rt);
    let v = rt
        .rotation_job(ADMIN, again)
        .map(|v| (v.old_version, v.new_version))
        .unwrap();
    assert_eq!(v, (2, 3));
    walk(
        &rt,
        &fake,
        again,
        &[
            RotationStep::Stage,
            RotationStep::Canary,
            RotationStep::Activate,
        ],
    );
    assert_eq!(issued(&e, &rt).unwrap(), NEW);
    assert_eq!(states(&rt).last(), Some(&(3, EntryState::Active)));
}

// ---- a candidate is erased when its job fails ---------------------------------------

#[test]
fn a_failed_canary_an_abort_and_a_failed_job_erase_the_candidate() {
    // A failed canary.
    let e = envr();
    let rt = stocked(&e);
    let fake = Fake::new();
    *fake.canary.lock().unwrap() = CanaryOutcome::Failed;
    let job = start(&rt);
    walk(&rt, &fake, job, &[RotationStep::Stage]);
    assert_eq!(states(&rt).len(), 2);
    let v = step(&rt, &fake, job, RotationStep::Canary).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);
    assert!(rt
        .inner
        .lock()
        .unwrap()
        .vault
        .as_ref()
        .unwrap()
        .candidate_of(KEY)
        .is_none());

    // An abort after staging, and a restart.
    let e = envr();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    walk(&rt, &fake, job, &[RotationStep::Stage]);
    let v = rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(v.state, RotationState::Failed);
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    drop(rt);
    let rt = e.reopen();
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);
    // The version is free again: a new job stages and activates it.
    let job = start(&rt);
    walk(
        &rt,
        &fake,
        job,
        &[
            RotationStep::Stage,
            RotationStep::Canary,
            RotationStep::Activate,
        ],
    );
    assert_eq!(issued(&e, &rt).unwrap(), NEW);
}

#[test]
fn a_stage_that_fails_or_is_ambiguous_stages_nothing_in_the_vault() {
    for outcome in [
        StageOutcome::Failed,
        StageOutcome::Ambiguous,
        StageOutcome::Unsupported,
    ] {
        let e = envr();
        let rt = stocked(&e);
        let fake = Fake::new();
        *fake.stage.lock().unwrap() = outcome;
        let job = start(&rt);
        let _ = step(&rt, &fake, job, RotationStep::Stage);
        assert_eq!(states(&rt), [(1, EntryState::Active)]);
        assert_eq!(issued(&e, &rt).unwrap(), ROOT);
    }
}

// ---- who may send the candidate, and when --------------------------------------------

#[test]
fn only_the_jobs_broker_with_a_stage_in_flight_and_real_bytes_seals_a_candidate() {
    let e = envr();
    let rt = stocked(&e);
    let job = start(&rt);
    let bytes = || ccsd_protocol::SecretBytes::new(NEW.to_vec());
    // No stage in flight yet.
    assert_eq!(
        rt.rotation_report_candidate(BROKER_A, job, [5; 32], bytes()),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
    let RotationAdvance::Order(_) = rt
        .rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap()
    else {
        panic!("stage is an order")
    };
    // The administrator, an unrelated UID and another provider's broker.
    for uid in [ADMIN, APP, BROKER_B] {
        assert_eq!(
            rt.rotation_report_candidate(uid, job, [5; 32], bytes()),
            Err(Refusal::Unauthorized),
            "{uid}"
        );
    }
    // A plain staged report carries no bytes, and empty bytes are no bytes.
    assert_eq!(
        rt.rotation_report(BROKER_A, job, RotationReport::Staged { candidate: [5; 32] }),
        Err(Refusal::Rotation(RotationFault::NoCandidate))
    );
    assert_eq!(
        rt.rotation_report_candidate(
            BROKER_A,
            job,
            [5; 32],
            ccsd_protocol::SecretBytes::new(Vec::new())
        ),
        Err(Refusal::Rotation(RotationFault::NoCandidate))
    );
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Requested
    );
    // The right broker seals it.
    let v = rt
        .rotation_report_candidate(BROKER_A, job, [5; 32], bytes())
        .unwrap();
    assert_eq!(v.state, RotationState::Staged);
    assert_eq!(states(&rt)[1], (2, EntryState::Candidate));
    // A second candidate for the same job is not accepted.
    assert_eq!(
        rt.rotation_report_candidate(BROKER_A, job, [5; 32], bytes()),
        Err(Refusal::Rotation(RotationFault::UnexpectedReport))
    );
}

#[test]
fn a_late_stage_report_drops_the_bytes_and_seals_nothing() {
    let e = envr();
    let rt = stocked(&e);
    let job = start(&rt);
    rt.rotation_advance(ADMIN, job, RotationStep::Stage)
        .unwrap();
    e.advance(ROTATION_STEP_DEADLINE_SECS + 1);
    let s = ccsd_protocol::SecretBytes::new(NEW.to_vec());
    assert_eq!(
        rt.rotation_report_candidate(BROKER_A, job, [5; 32], s),
        Err(Refusal::Rotation(RotationFault::Late))
    );
    assert_eq!(states(&rt), [(1, EntryState::Active)]);
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::OutcomeUnknown
    );
}

#[test]
fn an_activation_refused_leaves_the_old_bytes_served() {
    // Bad state: activate before the canary passed.
    let e = envr();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    walk(&rt, &fake, job, &[RotationStep::Stage]);
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Activate),
        Err(Refusal::Rotation(RotationFault::BadState))
    );
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);

    // Deadline: the job's deadline passed before activation.
    let e = envr();
    let (rt, _fake, job) = ready_to_activate(&e);
    e.advance(4000);
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Activate),
        Err(Refusal::Rotation(RotationFault::Late))
    );
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);
    assert_eq!(states(&rt)[0], (1, EntryState::Active));

    // Not an administrator, or no rule.
    let e = envr();
    let (rt, _fake, job) = ready_to_activate(&e);
    for uid in [APP, ADMIN_NO_RULE] {
        assert!(rt
            .rotation_advance(uid, job, RotationStep::Activate)
            .is_err());
    }
    assert_eq!(issued(&e, &rt).unwrap(), ROOT);

    // The candidate was replaced by an import: core will not activate a job
    // whose candidate is gone.
    let e = envr();
    let (rt, _fake, job) = ready_to_activate(&e);
    rt.import_secret(
        ADMIN,
        APP,
        KEY,
        1,
        "prov-a",
        Zeroizing::new(b"IMPORTED".to_vec()),
    )
    .unwrap();
    assert_eq!(
        rt.rotation_advance(ADMIN, job, RotationStep::Activate),
        Err(Refusal::Rotation(RotationFault::CandidateMissing))
    );
    assert_eq!(issued(&e, &rt).unwrap(), b"IMPORTED");
}

// ---- a crash on either side of every vault-changing record -----------------------------

/// What a crash leaves, for the record `op` writes.
#[derive(Clone, Copy, Debug)]
enum Boundary {
    /// Before the journal record: the append fails, the new file is removed.
    BeforeRecord,
    /// After the record, before the vault file was installed.
    AfterRecordBeforeInstall,
    /// After both.
    AfterInstall,
}

#[derive(Clone, Copy, Debug)]
enum Crashed {
    Stage,
    Activate,
    Retire,
    Abort,
}

/// Runs `which` with a crash at `at`, restarts, and returns the job view, the
/// states and the issued bytes.
fn crash_at(which: Crashed, at: Boundary) -> (RotationJobView, Vec<(u64, EntryState)>, Vec<u8>) {
    let e = envr();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    let upto: &[RotationStep] = match which {
        Crashed::Stage => &[],
        Crashed::Activate => &[RotationStep::Stage, RotationStep::Canary],
        Crashed::Retire => &[
            RotationStep::Stage,
            RotationStep::Canary,
            RotationStep::Activate,
        ],
        Crashed::Abort => &[RotationStep::Stage],
    };
    walk(&rt, &fake, job, upto);
    // The stage report and the retire report are the broker's settle of an
    // intent the human's advance made durable: advance first.
    let settle = match which {
        Crashed::Stage => {
            rt.rotation_advance(ADMIN, job, RotationStep::Stage)
                .unwrap();
            true
        }
        Crashed::Retire => {
            rt.rotation_advance(ADMIN, job, RotationStep::Retire)
                .unwrap();
            true
        }
        _ => false,
    };
    let before = std::fs::read(e.dir.path().join(VAULT_FILE)).unwrap();
    let fail = Arc::clone(&rt.inner.lock().unwrap().journal.fail_appends);
    if matches!(at, Boundary::BeforeRecord) {
        fail.store(true, Ordering::SeqCst);
    }
    let r = match which {
        Crashed::Stage => rt
            .rotation_report_candidate(
                BROKER_A,
                job,
                digest(),
                ccsd_protocol::SecretBytes::new(NEW.to_vec()),
            )
            .map(|_| ()),
        Crashed::Activate => rt
            .rotation_advance(ADMIN, job, RotationStep::Activate)
            .map(|_| ()),
        Crashed::Retire => rt
            .rotation_report(
                BROKER_A,
                job,
                RotationReport::Retired(RevokeOutcome::Confirmed),
            )
            .map(|_| ()),
        Crashed::Abort => rt.rotation_abort(ADMIN, job).map(|_| ()),
    };
    let _ = settle;
    match at {
        Boundary::BeforeRecord => {
            assert_eq!(r, Err(Refusal::JournalFault), "{which:?}");
            // Nothing was installed and no leftover file stays.
            assert_eq!(
                std::fs::read(e.dir.path().join(VAULT_FILE)).unwrap(),
                before
            );
            assert!(!e.dir.path().join("vault.db.new").exists());
            drop(rt);
        }
        Boundary::AfterRecordBeforeInstall => {
            r.unwrap();
            let after = std::fs::read(e.dir.path().join(VAULT_FILE)).unwrap();
            assert_ne!(after, before, "{which:?} changed no vault");
            drop(rt);
            std::fs::write(e.dir.path().join(VAULT_FILE), &before).unwrap();
            std::fs::write(e.dir.path().join("vault.db.new"), &after).unwrap();
        }
        Boundary::AfterInstall => {
            r.unwrap();
            drop(rt);
        }
    }
    let rt = e.reopen();
    assert!(!e.dir.path().join("vault.db.new").exists());
    let view = rt.rotation_job(ADMIN, job).unwrap();
    let bytes = issued(&e, &rt).unwrap();
    // The restarted job and vault agree with each other, whatever the boundary.
    let issued_new = bytes == NEW;
    assert_eq!(issued_new, view.issued_version == view.new_version);
    (view, states(&rt), bytes)
}

#[test]
fn a_crash_on_either_side_of_the_stage_record_leaves_no_candidate_or_a_whole_one() {
    use Boundary::*;
    // Before the record: the old version is issued and no candidate survives.
    let (v, st, bytes) = crash_at(Crashed::Stage, BeforeRecord);
    assert_eq!(bytes, ROOT);
    assert_eq!(st, [(1, EntryState::Active)]);
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    assert_eq!(v.issued_version, 1);
    // After the record, with or without the install: staged, sealed, not issued.
    for at in [AfterRecordBeforeInstall, AfterInstall] {
        let (v, st, bytes) = crash_at(Crashed::Stage, at);
        assert_eq!(bytes, ROOT, "{at:?}");
        assert_eq!(
            st,
            [(1, EntryState::Active), (2, EntryState::Candidate)],
            "{at:?}"
        );
        assert_eq!(v.state, RotationState::Staged);
        assert!(!v.activated);
    }
}

#[test]
fn a_crash_on_either_side_of_the_activate_record_is_the_old_state_or_the_new_never_a_mix() {
    use Boundary::*;
    let (v, st, bytes) = crash_at(Crashed::Activate, BeforeRecord);
    assert_eq!(bytes, ROOT);
    assert_eq!(st, [(1, EntryState::Active), (2, EntryState::Candidate)]);
    assert_eq!(v.state, RotationState::CanaryPassed);
    assert!(!v.activated);
    for at in [AfterRecordBeforeInstall, AfterInstall] {
        let (v, st, bytes) = crash_at(Crashed::Activate, at);
        assert_eq!(bytes, NEW, "{at:?}");
        assert_eq!(
            st,
            [(1, EntryState::Retiring), (2, EntryState::Active)],
            "{at:?}"
        );
        assert_eq!(v.state, RotationState::Active);
        assert!(v.activated && v.old_retiring);
    }
}

#[test]
fn a_crash_on_either_side_of_the_retire_record_keeps_or_erases_the_old_key_with_the_job() {
    use Boundary::*;
    // Before the record the retire's intent is durable and its settle is not:
    // the job is an unknown outcome, the new version is issued, the old key
    // is kept.
    let (v, st, bytes) = crash_at(Crashed::Retire, BeforeRecord);
    assert_eq!(bytes, NEW);
    assert_eq!(st, [(1, EntryState::Retiring), (2, EntryState::Active)]);
    assert_eq!(v.state, RotationState::OutcomeUnknown);
    assert!(v.old_retiring);
    for at in [AfterRecordBeforeInstall, AfterInstall] {
        let (v, st, bytes) = crash_at(Crashed::Retire, at);
        assert_eq!(bytes, NEW, "{at:?}");
        assert_eq!(st, [(1, EntryState::Retired), (2, EntryState::Active)]);
        assert_eq!(v.state, RotationState::Complete);
        assert!(!v.old_retiring);
    }
}

#[test]
fn a_crash_on_either_side_of_the_abort_record_keeps_or_erases_the_candidate_with_the_job() {
    use Boundary::*;
    let (v, st, bytes) = crash_at(Crashed::Abort, BeforeRecord);
    assert_eq!(bytes, ROOT);
    assert_eq!(st, [(1, EntryState::Active), (2, EntryState::Candidate)]);
    assert_eq!(v.state, RotationState::Staged);
    for at in [AfterRecordBeforeInstall, AfterInstall] {
        let (v, st, bytes) = crash_at(Crashed::Abort, at);
        assert_eq!(bytes, ROOT);
        assert_eq!(st, [(1, EntryState::Active)]);
        assert_eq!(v.state, RotationState::Failed);
    }
}

#[test]
fn a_leftover_file_that_is_not_the_committed_one_is_not_rolled_forward() {
    let e = envr();
    let (rt, _fake, job) = ready_to_activate(&e);
    let before = std::fs::read(e.dir.path().join(VAULT_FILE)).unwrap();
    rt.rotation_advance(ADMIN, job, RotationStep::Activate)
        .unwrap();
    drop(rt);
    // The vault rolled back to before the flip and the leftover is the old
    // file: the journal's record names the new hash, so this is refused.
    std::fs::write(e.dir.path().join(VAULT_FILE), &before).unwrap();
    std::fs::write(e.dir.path().join("vault.db.new"), &before).unwrap();
    assert!(matches!(
        Runtime::open(e.cfg()),
        Err(Refusal::Vault(VaultFault::RolledBack))
    ));
}

// ---- defeat runs --------------------------------------------------------------------------

/// Walks a rotation to activation and returns what a broker is then issued,
/// as an error when it is still the old bytes.
fn new_bytes_after_activation(defeat_flip: bool) -> Result<(), String> {
    let mut e = envr();
    e.defeat_flip = defeat_flip;
    let (rt, fake, job) = ready_to_activate(&e);
    walk(&rt, &fake, job, &[RotationStep::Activate]);
    let got = issued(&e, &rt).map_err(|x| format!("{x:?}"))?;
    if got == NEW {
        Ok(())
    } else {
        Err("the old bytes are still issued after activation".into())
    }
}

#[test]
fn activation_serves_the_new_bytes() {
    new_bytes_after_activation(false).unwrap();
}

#[test]
fn defeat_run_skipping_the_vault_flip_serves_the_old_bytes_and_the_release_test_fails() {
    let err = new_bytes_after_activation(true).expect_err("the flip was skipped and not noticed");
    assert!(err.contains("old bytes"), "{err}");
}

// ---- no copy of the candidate outside the sealed entry --------------------------------

#[test]
fn the_candidates_bytes_are_in_no_debug_output_no_audit_record_and_no_clear_file() {
    let e = envr();
    let rt = stocked(&e);
    let fake = Fake::new();
    let job = start(&rt);
    // Debug of the pieces that carry the bytes.
    let out = {
        let call = match rt
            .rotation_advance(ADMIN, job, RotationStep::Stage)
            .unwrap()
        {
            RotationAdvance::Order(c) => c,
            RotationAdvance::Activated => unreachable!(),
        };
        fake.stage_rotation(&call)
    };
    let shown = format!("{out:?}");
    assert!(!shown.contains("SYNTHETIC"), "{shown}");
    assert!(shown.contains("redacted"), "{shown}");
    let msg = ccsd_protocol::Message::RotationCandidate {
        job_id: job,
        handle: digest(),
        secret: ccsd_protocol::SecretBytes::new(NEW.to_vec()),
    };
    assert!(!format!("{msg:?}").contains("SYNTHETIC"));
    // Settle the stage and finish the rotation, then scan every file, the
    // vault and the journal (with its audit records) included.
    if let StageOutcome::Staged { candidate, secret } = out {
        rt.rotation_report_candidate(BROKER_A, job, candidate, secret)
            .unwrap();
    }
    walk(
        &rt,
        &fake,
        job,
        &[
            RotationStep::Canary,
            RotationStep::Activate,
            RotationStep::Retire,
        ],
    );
    assert_eq!(issued(&e, &rt).unwrap(), NEW);
    rt.shutdown_clean().unwrap();
    let mut scanned = 0;
    for entry in std::fs::read_dir(e.dir.path()).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            let bytes = std::fs::read(&p).unwrap();
            scanned += 1;
            for needle in [NEW, ROOT, &b"SYNTHETIC-CANDIDATE"[..]] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "{p:?} holds a clear secret"
                );
            }
        }
    }
    assert!(scanned >= 3, "the journal, the vault and the latch");
}

// ---- the vault format and its invariants -------------------------------------------------

mod format {
    use super::*;
    use crate::seal::{SealBackend, SoftwareSeal};
    use crate::vault::Vault;

    fn base() -> (tempfile::TempDir, SoftwareSeal, Vault) {
        let d = tempfile::tempdir().unwrap();
        let s = SoftwareSeal::create(&d.path().join("kek")).unwrap();
        let v = Vault::empty([3; 16], 1, s.epoch());
        let (v, _) = v.with_import(&s, 7, "/app/a", 1, "p", b"OLD", 1).unwrap();
        (d, s, v)
    }

    #[test]
    fn candidate_and_retiring_entries_round_trip_and_open_after_the_flip() {
        let (_d, s, v) = base();
        let c = v.with_candidate(&s, "/app/a", 1, 2, b"NEW", 2).unwrap();
        let (bytes, _) = c.encode(&s).unwrap();
        let (c, _) = Vault::decode(&bytes, &s).unwrap();
        assert!(c.candidate_of("/app/a").is_some());
        let a = c.with_activate("/app/a", 1, 2).unwrap();
        let (bytes, _) = a.encode(&s).unwrap();
        let (a, _) = Vault::decode(&bytes, &s).unwrap();
        let live = a.latest_active("/app/a").unwrap();
        assert_eq!(live.version, 2);
        assert_eq!(&a.open_entry(&s, live).unwrap()[..], b"NEW");
        assert!(a.candidate_of("/app/a").is_none());
        // The data context does not name the state, so the flip kept it valid,
        // and the retiring entry still holds its key until erased.
        assert_eq!(a.info("/app/a")[0].state, EntryState::Retiring);
        let done = a.with_erase("/app/a", 1, EntryState::Retiring).unwrap();
        assert_eq!(done.info("/app/a")[0].state, EntryState::Retired);
    }

    #[test]
    fn a_restore_rewraps_a_candidate_and_a_retiring_key_too() {
        let (_d, s, v) = base();
        let c = v.with_candidate(&s, "/app/a", 1, 2, b"NEW", 2).unwrap();
        let r = c.rewrapped_for(&s, 2).unwrap();
        let a = r.with_activate("/app/a", 1, 2).unwrap();
        let live = a.latest_active("/app/a").unwrap();
        assert_eq!(&a.open_entry(&s, live).unwrap()[..], b"NEW");
    }

    #[test]
    fn a_second_candidate_or_a_stale_activation_is_refused() {
        let (_d, s, v) = base();
        let c = v.with_candidate(&s, "/app/a", 1, 2, b"NEW", 2).unwrap();
        assert_eq!(
            c.with_candidate(&s, "/app/a", 1, 3, b"X", 3).unwrap_err(),
            VaultFault::AlreadyImported
        );
        assert_eq!(
            v.with_candidate(&s, "/app/a", 5, 6, b"X", 3).unwrap_err(),
            VaultFault::NoSuchSecret
        );
        assert_eq!(
            v.with_activate("/app/a", 1, 2).unwrap_err(),
            VaultFault::NoSuchSecret
        );
        assert_eq!(
            v.with_candidate(&s, "/app/a", 1, 2, b"", 3).unwrap_err(),
            VaultFault::TooLarge
        );
    }

    #[test]
    fn an_import_erases_a_staged_candidate_and_a_retiring_version() {
        let (_d, s, v) = base();
        let c = v.with_candidate(&s, "/app/a", 1, 2, b"NEW", 2).unwrap();
        let (i, version) = c.with_import(&s, 7, "/app/a", 1, "p", b"IMP", 3).unwrap();
        assert_eq!(version, 3);
        assert!(i.candidate_of("/app/a").is_none());
        assert_eq!(i.latest_active("/app/a").unwrap().version, 3);
    }
}
