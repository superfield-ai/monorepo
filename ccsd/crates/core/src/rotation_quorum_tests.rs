//! Tier 2 rotation under a quorum (ADR 0007, ADR 0001, ADR 0005).
//!
//! Honest scope: every approver is a SOFTWARE approver, a P-256 key an
//! in-process object holds. The quorum key is a P-256 key the test holds. No
//! hardware module, no separate device, one host UID, a LOCAL FIXTURE
//! PROVIDER. A restart is a dropped `Runtime` over the same journal. These
//! tests show the quorum check, the bundle's binding and its single use, the
//! custody of the candidate and the restart rules. They show nothing about a
//! hardware quorum.

use p256::elliptic_curve::sec1::ToSec1Point;
use p256::SecretKey;

use super::*;
use crate::approval::{
    ApprovalAction, ApprovalFault, ApprovalRequest, Approver, ApproverTier, Bundle, Roster,
    RosterEntry, SoftwareApprover,
};
use crate::vault::{EntryState, QuorumKey};

const T2: &str = "/app/t2";

struct Team {
    approvers: Vec<SoftwareApprover>,
    quorum_secret: SecretKey,
}

fn quorum_secret() -> SecretKey {
    loop {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).unwrap();
        if let Ok(k) = SecretKey::from_slice(&b) {
            return k;
        }
    }
}

fn team(tier: u8) -> (Team, QuorumKey) {
    let secret = quorum_secret();
    let mut public = [0u8; 65];
    public.copy_from_slice(secret.public_key().to_sec1_point(false).as_bytes());
    let approvers = ["alice", "bob", "carol"]
        .iter()
        .map(|n| SoftwareApprover::generate(n).unwrap())
        .collect();
    (
        Team {
            approvers,
            quorum_secret: secret,
        },
        QuorumKey::new(public, tier).unwrap(),
    )
}

fn sign(request: &[u8], payload: &[u8], by: &[&SoftwareApprover]) -> Vec<u8> {
    let req = ApprovalRequest::decode(request).unwrap();
    Bundle {
        request: request.to_vec(),
        payload: payload.to_vec(),
        sigs: by.iter().map(|a| a.approve(&req).unwrap()).collect(),
    }
    .encode()
}

/// The first roster: every approver signs it. M of the three.
fn enroll(rt: &Runtime, t: &Team, m: u8) {
    let mut entries: Vec<RosterEntry> = t
        .approvers
        .iter()
        .map(|a| RosterEntry {
            id: a.approver_id().to_string(),
            public_key: a.public_key(),
            tier: ApproverTier::Software,
            revoked: false,
        })
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    let roster = Roster {
        store_id: STORE,
        epoch: 1,
        threshold: m,
        entries,
    };
    let payload = roster.encode();
    let req = rt
        .approval_request(
            ADMIN,
            &TeamRequestSpec {
                action: ApprovalAction::RosterChange,
                target: String::new(),
                payload: payload.clone(),
                recipient_key_hash: None,
                validity_secs: 300,
            },
        )
        .unwrap();
    let all: Vec<&SoftwareApprover> = t.approvers.iter().collect();
    rt.approval_execute(ADMIN, &sign(&req, &payload, &all))
        .unwrap();
}

fn t2_policy() -> Policy {
    let mut r = rule("rot", RuleKind::Allow, "/app/**", Constraints::default());
    r.selectors.actions = BTreeSet::from([policy::Action::Rotate]);
    r.selectors.uids = BTreeSet::from([ADMIN]);
    r.selectors.tiers = BTreeSet::from([1, 2]);
    let mut p = policy(vec![r]);
    p.policy_epoch = 7;
    p
}

/// A store with the ceremony configured: a roster of three (M of them
/// sign), the quorum key, a Tier 2 secret at `T2` and a Tier 1 secret.
fn stocked_t2(e: &mut Env, t: &Team, q: QuorumKey, m: u8) -> Runtime {
    e.sources = false;
    e.quorum_key = Some(q);
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &t2_policy().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    enroll(&rt, t, m);
    let v = || Zeroizing::new(ROOT.to_vec());
    rt.import_new_secret(ADMIN, APP, T2, 2, "prov-a", v())
        .unwrap();
    rt.import_new_secret(ADMIN, APP, "/app/t1", 1, "prov-a", v())
        .unwrap();
    rt
}

fn who<'a>(t: &'a Team, names: &[&str]) -> Vec<&'a SoftwareApprover> {
    names
        .iter()
        .map(|n| t.approvers.iter().find(|a| a.approver_id() == *n).unwrap())
        .collect()
}

fn ask(rt: &Runtime, step: QuorumStep, job: [u8; 16]) -> PendingRequest {
    rt.rotation_approval_request(
        ADMIN,
        &RotationApprovalSpec {
            step,
            path: T2.into(),
            job_id: job,
            validity_secs: 300,
        },
    )
    .unwrap()
}

fn bundle_for(rt: &Runtime, t: &Team, step: QuorumStep, job: [u8; 16], by: &[&str]) -> Vec<u8> {
    let p = ask(rt, step, job);
    sign(&p.request, &p.payload, &who(t, by))
}

fn quorum_start(rt: &Runtime, t: &Team) -> [u8; 16] {
    let b = bundle_for(rt, t, QuorumStep::Start, [0; 16], &["alice", "bob"]);
    rt.rotation_start_approved(ADMIN, &b, None, 3600, 604_800)
        .unwrap()
        .job_id
}

fn fault(f: ApprovalFault) -> Refusal {
    Refusal::Approval(f)
}

fn entry_of(rt: &Runtime, version: u64) -> crate::vault::SecretInfo {
    rt.inspect_secret(ADMIN, T2)
        .unwrap()
        .into_iter()
        .find(|i| i.version == version)
        .unwrap()
}

// ---- the happy path ------------------------------------------------------------

#[test]
fn a_quorum_rotates_a_tier_2_secret_and_core_cannot_open_the_candidate() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let fake = Fake::new();
    let job = quorum_start(&rt, &t);
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Requested
    );
    // Staging and the canary are provider effects: no quorum.
    assert_eq!(
        step(&rt, &fake, job, RotationStep::Stage).unwrap().state,
        RotationState::Staged
    );
    // The candidate is sealed to the quorum key and labelled software.
    let c = entry_of(&rt, 2);
    assert_eq!(
        (c.state, c.tier, c.approver_tier),
        (EntryState::Candidate, 2, 1)
    );
    step(&rt, &fake, job, RotationStep::Canary).unwrap();
    let b = bundle_for(&rt, &t, QuorumStep::Activate, job, &["bob", "carol"]);
    assert!(matches!(
        rt.rotation_advance_approved(ADMIN, &b, QuorumStep::Activate)
            .unwrap(),
        RotationAdvance::Activated
    ));
    let b = bundle_for(&rt, &t, QuorumStep::Retire, job, &["alice", "carol"]);
    assert!(matches!(
        rt.rotation_advance_approved(ADMIN, &b, QuorumStep::Retire)
            .unwrap(),
        RotationAdvance::Order(_)
    ));
    let done = rt
        .rotation_report(
            BROKER_A,
            job,
            RotationReport::Retired(RevokeOutcome::Confirmed),
        )
        .unwrap();
    assert_eq!(done.state, RotationState::Complete);
    assert!(done.activated && done.rotated);
    assert_eq!(entry_of(&rt, 2).state, EntryState::Active);
    assert_eq!(entry_of(&rt, 1).state, EntryState::Retired);
    assert_eq!(entry_of(&rt, 2).approver_tier, 1);
    // Core cannot open the new value with its own keys. The quorum key does.
    let g = rt.guard().unwrap();
    let v = g.vault.as_ref().unwrap();
    let seal = g.seal.as_ref().unwrap();
    let entry = v.latest_active(T2).unwrap();
    assert_eq!(
        v.open_entry(seal, entry).unwrap_err(),
        VaultFault::UnsupportedTier
    );
    assert_eq!(
        v.open_with_quorum_key(&t.quorum_secret, T2, 2).unwrap(),
        CANDIDATE_SECRET
    );
    // A different key does not.
    assert!(v.open_with_quorum_key(&quorum_secret(), T2, 2).is_none());
}

#[test]
fn a_software_quorum_is_never_labelled_hardware_even_if_the_key_claims_it() {
    let mut e = env();
    let (t, q) = team(2);
    let rt = stocked_t2(&mut e, &t, q, 2);
    // The imported entry carries the configured label, the candidate the
    // lower of it and the tier the start bundle proved.
    assert_eq!(entry_of(&rt, 1).approver_tier, 2);
    let job = quorum_start(&rt, &t);
    step(&rt, &Fake::new(), job, RotationStep::Stage).unwrap();
    assert_eq!(entry_of(&rt, 2).approver_tier, 1);
}

// ---- the quorum, the step and the single use ---------------------------------

/// A single administrator, a share short, a replay and a wrong step are all
/// refused. With `defeat` the single-administrator and replay checks are off.
fn quorum_checks(defeat_single: bool, defeat_replay: bool) -> Result<(), String> {
    let mut e = env();
    e.defeat_t2_single = defeat_single;
    e.defeat_t2_replay = defeat_replay;
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let fake = Fake::new();
    let want = |what: &str, got: Result<(), Refusal>, w: Refusal| {
        if got == Err(w.clone()) {
            Ok(())
        } else {
            Err(format!("{what}: wanted {w:?}, got {got:?}"))
        }
    };
    // A single administrator starts nothing.
    want(
        "single admin start",
        rt.rotation_start(ADMIN, T2, None, 3600, 604_800)
            .map(|_| ()),
        Refusal::QuorumRequired,
    )?;
    // One share short.
    let one = bundle_for(&rt, &t, QuorumStep::Start, [0; 16], &["alice"]);
    want(
        "one share",
        rt.rotation_start_approved(ADMIN, &one, None, 3600, 604_800)
            .map(|_| ()),
        fault(ApprovalFault::BelowQuorum),
    )?;
    let job = quorum_start(&rt, &t);
    step(&rt, &fake, job, RotationStep::Stage).map_err(|e| format!("{e:?}"))?;
    step(&rt, &fake, job, RotationStep::Canary).map_err(|e| format!("{e:?}"))?;
    // A single administrator activates nothing.
    want(
        "single admin activate",
        rt.rotation_advance(ADMIN, job, RotationStep::Activate)
            .map(|_| ()),
        Refusal::QuorumRequired,
    )?;
    // An activation bundle presented to the retire step.
    let act = bundle_for(&rt, &t, QuorumStep::Activate, job, &["alice", "bob"]);
    match rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Retire) {
        Err(Refusal::Rotation(RotationFault::WrongStep)) => {}
        other => return Err(format!("wrong step: got {other:?}")),
    }
    rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Activate)
        .map_err(|e| format!("activate: {e:?}"))?;
    // The same bundle again, and for the retire step: refused, the job moves
    // on only by a fresh bundle.
    match rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Activate) {
        Err(Refusal::Approval(ApprovalFault::Replayed)) => {}
        other => return Err(format!("replay: got {other:?}")),
    }
    match rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Retire) {
        Err(Refusal::Rotation(RotationFault::WrongStep)) => {}
        other => return Err(format!("reuse for retire: got {other:?}")),
    }
    want(
        "single admin retire",
        rt.rotation_advance(ADMIN, job, RotationStep::Retire)
            .map(|_| ()),
        Refusal::QuorumRequired,
    )?;
    if rt.rotation_job(ADMIN, job).unwrap().state != RotationState::Active {
        return Err("a refused retire moved the job".into());
    }
    Ok(())
}

#[test]
fn quorum_one_share_short_single_admin_replay_and_wrong_step_are_refused() {
    quorum_checks(false, false).unwrap();
}

#[test]
fn defeat_run_a_single_administrator_start_is_detected() {
    let err = quorum_checks(true, false).expect_err("the defeat went unnoticed");
    assert!(err.contains("single admin start"), "{err}");
}

#[test]
fn defeat_run_a_bundle_reused_for_the_retire_step_is_detected() {
    let err = quorum_checks(false, true).expect_err("the defeat went unnoticed");
    assert!(
        err.contains("wrong step") || err.contains("replay"),
        "{err}"
    );
}

#[test]
fn a_bundle_for_another_job_or_a_moved_job_is_stale() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let fake = Fake::new();
    let job = quorum_start(&rt, &t);
    step(&rt, &fake, job, RotationStep::Stage).unwrap();
    step(&rt, &fake, job, RotationStep::Canary).unwrap();
    let act = bundle_for(&rt, &t, QuorumStep::Activate, job, &["alice", "bob"]);
    // The job is aborted after the approvers signed: the bundle is stale.
    rt.rotation_abort(ADMIN, job).unwrap();
    assert_eq!(
        rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Activate)
            .unwrap_err(),
        fault(ApprovalFault::StalePrecondition)
    );
    // An approval request for a job that is not at that step is refused.
    let spec = RotationApprovalSpec {
        step: QuorumStep::Retire,
        path: T2.into(),
        job_id: job,
        validity_secs: 300,
    };
    assert_eq!(
        rt.rotation_approval_request(ADMIN, &spec).unwrap_err(),
        Refusal::Rotation(RotationFault::BadState)
    );
}

#[test]
fn an_outsider_cannot_ask_and_a_tier_1_secret_has_no_quorum_rotation() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let spec = RotationApprovalSpec {
        step: QuorumStep::Start,
        path: T2.into(),
        job_id: [0; 16],
        validity_secs: 300,
    };
    assert_eq!(
        rt.rotation_approval_request(APP, &spec).unwrap_err(),
        Refusal::Unauthorized
    );
    // A Tier 1 secret has no quorum rotation.
    let t1 = RotationApprovalSpec {
        path: "/app/t1".into(),
        ..spec
    };
    assert_eq!(
        rt.rotation_approval_request(ADMIN, &t1).unwrap_err(),
        Refusal::Rotation(RotationFault::NotTier2)
    );
}

// ---- Tier 0 and Tier 1 unchanged, Tier 2 refused until configured ------------

#[test]
fn tier_1_rotation_is_unchanged_with_the_ceremony_configured() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let fake = Fake::new();
    let job = rt
        .rotation_start(ADMIN, "/app/t1", None, 3600, 604_800)
        .unwrap()
        .job_id;
    for s in [
        RotationStep::Stage,
        RotationStep::Canary,
        RotationStep::Activate,
        RotationStep::Retire,
    ] {
        step(&rt, &fake, job, s).unwrap();
    }
    assert_eq!(
        rt.rotation_job(ADMIN, job).unwrap().state,
        RotationState::Complete
    );
}

#[test]
fn tier_2_stays_refused_by_name_until_the_ceremony_is_configured() {
    // No roster and no key: a Tier 2 import and the rotation policy check are
    // both refused.
    let mut e = env();
    e.sources = false;
    let rt = stocked(&e);
    assert_eq!(
        rt.import_new_secret(ADMIN, APP, T2, 2, "prov-a", Zeroizing::new(ROOT.to_vec()))
            .unwrap_err(),
        Refusal::Vault(VaultFault::UnsupportedTier)
    );
    let mut g = rt.guard().unwrap();
    assert_eq!(
        g.authorize_rotation(ADMIN, [1; 16], T2, 2).unwrap_err(),
        Refusal::Rotation(RotationFault::TierNotSupported)
    );
    drop(g);
    // A key but no roster is still not configured.
    let (_t, q) = team(1);
    let mut e2 = env();
    e2.sources = false;
    e2.quorum_key = Some(q);
    let rt2 = stocked(&e2);
    let mut g = rt2.guard().unwrap();
    assert_eq!(
        g.authorize_rotation(ADMIN, [1; 16], T2, 2).unwrap_err(),
        Refusal::Rotation(RotationFault::TierNotSupported)
    );
    // A roster but no key is not configured either.
    drop(g);
    let (t3, _q) = team(1);
    let mut e3 = env();
    e3.sources = false;
    let rt3 = Runtime::bootstrap(e3.cfg()).unwrap();
    rt3.apply_policy(ADMIN, &t2_policy().encode()).unwrap();
    enroll(&rt3, &t3, 2);
    let mut g = rt3.guard().unwrap();
    assert_eq!(
        g.authorize_rotation(ADMIN, [1; 16], T2, 2).unwrap_err(),
        Refusal::Rotation(RotationFault::TierNotSupported)
    );
}

#[test]
fn a_single_administrator_cannot_replace_a_tier_2_secret_by_import() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    assert_eq!(
        rt.import_secret(ADMIN, APP, T2, 2, "prov-a", Zeroizing::new(ROOT.to_vec()))
            .unwrap_err(),
        Refusal::QuorumRequired
    );
    assert_eq!(entry_of(&rt, 1).state, EntryState::Active);
}

// ---- restart and no leak ---------------------------------------------------------

#[test]
fn a_restart_mid_job_keeps_the_consumed_bundle_and_the_approver_label() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let fake = Fake::new();
    let p = ask(&rt, QuorumStep::Start, [0; 16]);
    let start = sign(&p.request, &p.payload, &who(&t, &["alice", "carol"]));
    let job = rt
        .rotation_start_approved(ADMIN, &start, None, 3600, 604_800)
        .unwrap()
        .job_id;
    drop(rt);
    // Restart before the stage: the start bundle stays consumed and the
    // job's approver tier is rebuilt, so the candidate is labelled.
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_start_approved(ADMIN, &start, None, 3600, 604_800)
            .unwrap_err(),
        fault(ApprovalFault::Replayed)
    );
    step(&rt, &fake, job, RotationStep::Stage).unwrap();
    step(&rt, &fake, job, RotationStep::Canary).unwrap();
    assert_eq!(entry_of(&rt, 2).approver_tier, 1);
    // A request made before a restart is still signable after it.
    let p = ask(&rt, QuorumStep::Activate, job);
    drop(rt);
    let rt = e.reopen();
    let act = sign(&p.request, &p.payload, &who(&t, &["bob", "carol"]));
    rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Activate)
        .unwrap();
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.rotation_advance_approved(ADMIN, &act, QuorumStep::Activate)
            .unwrap_err(),
        fault(ApprovalFault::Replayed)
    );
    let v = rt.rotation_job(ADMIN, job).unwrap();
    assert!(v.activated);
    assert_eq!(entry_of(&rt, 2).state, EntryState::Active);
    let g = rt.guard().unwrap();
    assert_eq!(
        g.vault
            .as_ref()
            .unwrap()
            .open_with_quorum_key(&t.quorum_secret, T2, 2)
            .unwrap(),
        CANDIDATE_SECRET
    );
}

#[test]
fn no_candidate_or_root_byte_reaches_the_journal_the_vault_or_the_audit_chain() {
    let mut e = env();
    let (t, q) = team(1);
    let rt = stocked_t2(&mut e, &t, q, 2);
    let fake = Fake::new();
    let job = quorum_start(&rt, &t);
    step(&rt, &fake, job, RotationStep::Stage).unwrap();
    step(&rt, &fake, job, RotationStep::Canary).unwrap();
    let b = bundle_for(&rt, &t, QuorumStep::Activate, job, &["alice", "bob"]);
    rt.rotation_advance_approved(ADMIN, &b, QuorumStep::Activate)
        .unwrap();
    rt.shutdown_clean().unwrap();
    let mut seen = 0;
    for ent in fs::read_dir(e.dir.path()).unwrap() {
        let path = ent.unwrap().path();
        if !path.is_file() {
            continue;
        }
        let raw = fs::read(&path).unwrap();
        seen += 1;
        for needle in [CANDIDATE_SECRET, ROOT] {
            assert!(
                !raw.windows(needle.len()).any(|w| w == needle),
                "{} holds a secret byte string",
                path.display()
            );
        }
    }
    assert!(seen >= 2);
}
