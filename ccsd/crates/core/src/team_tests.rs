//! Team authorization tests (ADR 0001, ADR 0004; milestone M3).
//!
//! Honest scope: every approver here is a SOFTWARE approver, a P-256 key an
//! in-process object holds (or a file under the test's own temp directory).
//! No hardware module is used or modeled, no approver runs on a separate
//! device, and every process is one host UID. A pass shows the bundle format,
//! the verifier, the state binding, the one-record consumption, the replay
//! and clock rules and the restore rule. It does not show a hardware M-of-N
//! ceremony.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;
use crate::approval::{
    check_window, render_request, verify_bundle, ApprovalSig, Approver, RosterEntry,
    SoftwareApprover, DOMAIN, MAX_FUTURE_SKEW_SECS,
};
use crate::audit::AuditRecord;
use crate::journal::Journal;
use crate::policy::tests::{policy, rule};
use crate::policy::{Constraints, RuleKind};

const STORE: [u8; 16] = [9; 16];
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;
const OUTSIDER: u32 = 77;

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    defeat_quorum: bool,
    defeat_stale: bool,
    defeat_pending: bool,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(10_000)),
        defeat_quorum: false,
        defeat_stale: false,
        defeat_pending: false,
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_approval_quorum = self.defeat_quorum;
        c.defeat_approval_stale_check = self.defeat_stale;
        c.defeat_pending_journal = self.defeat_pending;
        c
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn fresh(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        rt.apply_policy(ADMIN, &dev_policy(1).encode()).unwrap();
        rt
    }

    fn reopen(&self) -> Runtime {
        let (rt, rep) = Runtime::open(self.cfg()).unwrap();
        assert!(rep.unclean_shutdown);
        rt.confirm_reconcile(RESPONDER).unwrap();
        rt
    }

    fn journal_events(&self) -> Vec<Event> {
        let mut out = Vec::new();
        Journal::open(&self.cfg().journal_path(), |e, _| {
            out.push(e.clone());
            Ok(())
        })
        .unwrap();
        out
    }

    fn audit(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        Journal::open(&self.cfg().journal_path(), |_, a| {
            if let Some(a) = a {
                out.push(AuditRecord::decode(&a.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

fn dev_policy(epoch: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints::default(),
    )]);
    p.policy_epoch = epoch;
    p
}

/// A team policy at `epoch` for roster epoch `roster_epoch`. `tag` makes two
/// policies of one epoch differ.
fn team_policy(epoch: u64, roster_epoch: u64, tag: &str) -> Policy {
    let mut p = policy(vec![rule(
        tag,
        RuleKind::Allow,
        "/app/**",
        Constraints::default(),
    )]);
    p.policy_epoch = epoch;
    p.roster_epoch = roster_epoch;
    p.mode = Mode::Team;
    p
}

fn approvers(names: &[&str]) -> Vec<SoftwareApprover> {
    names
        .iter()
        .map(|n| SoftwareApprover::generate(n).unwrap())
        .collect()
}

fn roster_of(epoch: u64, m: u8, who: &[&SoftwareApprover], revoked: &[&str]) -> Roster {
    let mut entries: Vec<RosterEntry> = who
        .iter()
        .map(|a| RosterEntry {
            id: a.approver_id().to_string(),
            public_key: a.public_key(),
            tier: ApproverTier::Software,
            revoked: revoked.contains(&a.approver_id()),
        })
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    Roster {
        store_id: STORE,
        epoch,
        threshold: m,
        entries,
    }
}

fn spec(action: ApprovalAction, payload: Vec<u8>) -> TeamRequestSpec {
    TeamRequestSpec {
        action,
        target: String::new(),
        payload,
        recipient_key_hash: None,
        validity_secs: 300,
    }
}

fn bundle(request: &[u8], payload: &[u8], by: &[&SoftwareApprover]) -> Vec<u8> {
    let req = ApprovalRequest::decode(request).unwrap();
    Bundle {
        request: request.to_vec(),
        payload: payload.to_vec(),
        sigs: by.iter().map(|a| a.approve(&req).unwrap()).collect(),
    }
    .encode()
}

/// Request, sign by `by`, execute.
fn run(
    rt: &Runtime,
    s: TeamRequestSpec,
    by: &[&SoftwareApprover],
) -> Result<ApprovalOutcome, Refusal> {
    let req = rt.approval_request(ADMIN, &s).unwrap();
    rt.approval_execute(ADMIN, &bundle(&req, &s.payload, by))
}

fn bootstrap(rt: &Runtime, team: &[SoftwareApprover], m: u8) {
    let refs: Vec<&SoftwareApprover> = team.iter().collect();
    let roster = roster_of(1, m, &refs, &[]);
    let out = run(
        rt,
        spec(ApprovalAction::RosterChange, roster.encode()),
        &refs,
    )
    .unwrap();
    assert_eq!(out.roster_epoch, 1);
}

fn apply_team_policy(
    rt: &Runtime,
    epoch: u64,
    tag: &str,
    by: &[&SoftwareApprover],
) -> Result<ApprovalOutcome, Refusal> {
    let roster_epoch = rt.roster().unwrap().unwrap().epoch;
    run(
        rt,
        spec(
            ApprovalAction::PolicyApply,
            team_policy(epoch, roster_epoch, tag).encode(),
        ),
        by,
    )
}

fn fault(f: ApprovalFault) -> Refusal {
    Refusal::Approval(f)
}

fn policy_epoch(rt: &Runtime) -> u64 {
    rt.guard().unwrap().policy.as_ref().unwrap().policy_epoch
}

// ---- the request bytes -------------------------------------------------------

fn fixed_request(action: ApprovalAction) -> ApprovalRequest {
    ApprovalRequest {
        store_id: [1; 16],
        store_incarnation: 3,
        operation_id: [2; 16],
        nonce: [3; 32],
        action,
        target: "/team/key".into(),
        target_version: 7,
        expected_base_hash: [4; 32],
        payload_hash: approval::hash(&[]),
        requester_id: "ops".into(),
        requester_assurance: 1,
        policy_epoch: 5,
        roster_epoch: 2,
        issued_at: 1_000,
        expires_at: 1_300,
        recipient_key_hash: (action == ApprovalAction::Export).then_some([6; 32]),
    }
}

#[test]
fn golden_request_encoding_is_pinned() {
    // The 17-field array of ADR 0001. A change is a wire change.
    let req = fixed_request(ApprovalAction::PolicyApply);
    let bytes = req.encode();
    assert_eq!(hex::encode(&bytes), GOLDEN_REQUEST);
    assert_eq!(ApprovalRequest::decode(&bytes).unwrap(), req);
    // The signing input is SHA-256 over the domain then the bytes, once.
    let mut h = Sha256::new();
    h.update(b"CCSD-APPROVAL-v1");
    h.update(&bytes);
    let want: [u8; 32] = h.finalize().into();
    assert_eq!(req.signing_digest(), want);
    assert_eq!(DOMAIN, b"CCSD-APPROVAL-v1");
}

const GOLDEN_REQUEST: &str = "910150010101010101010101010101010101010350020202020202020202020202020202025820030303030303030303030303030303030303030303030303030303030303030301692f7465616d2f6b657907582004040404040404040404040404040404040404040404040404040404040404045820e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855636f70730105021903e8190514f6";

#[test]
fn a_request_that_is_not_canonical_is_refused() {
    let req = fixed_request(ApprovalAction::PolicyApply);
    let good = req.encode();
    // Trailing byte.
    let mut t = good.clone();
    t.push(0);
    assert_eq!(ApprovalRequest::decode(&t), Err(ApprovalFault::Malformed));
    // A 17-element array whose first integer (the version) has a long form.
    let mut long = vec![0x91, 0x18, 0x01];
    long.extend_from_slice(&good[2..]);
    assert_eq!(
        ApprovalRequest::decode(&long),
        Err(ApprovalFault::Malformed)
    );
    // Wrong version, wrong length, truncated.
    let mut v2 = good.clone();
    v2[1] = 2;
    assert_eq!(ApprovalRequest::decode(&v2), Err(ApprovalFault::Malformed));
    assert_eq!(
        ApprovalRequest::decode(&good[..good.len() - 1]),
        Err(ApprovalFault::Malformed)
    );
    // The recipient is mandatory for an export and null otherwise.
    let mut export = fixed_request(ApprovalAction::Export);
    export.recipient_key_hash = None;
    assert_eq!(
        ApprovalRequest::decode(&export.encode()),
        Err(ApprovalFault::Malformed)
    );
    let mut policy_with_recipient = fixed_request(ApprovalAction::PolicyApply);
    policy_with_recipient.recipient_key_hash = Some([6; 32]);
    assert_eq!(
        ApprovalRequest::decode(&policy_with_recipient.encode()),
        Err(ApprovalFault::Malformed)
    );
}

// ---- signatures --------------------------------------------------------------

#[test]
fn a_signature_is_low_s_over_the_domain_digest_hashed_once() {
    let a = SoftwareApprover::generate("alice").unwrap();
    let req = fixed_request(ApprovalAction::PolicyApply);
    let env = a.approve(&req).unwrap();
    let sig = Signature::from_slice(&env.signature).unwrap();
    assert_eq!(sig.normalize_s(), sig, "low-S");
    let vk = VerifyingKey::from_sec1_bytes(&a.public_key()).unwrap();
    // Independent verification: SHA-256(domain || request), once.
    vk.verify_prehash(&req.signing_digest(), &sig).unwrap();
    // Hashing a second time or dropping the domain does not verify.
    let twice = approval::hash(&req.signing_digest());
    assert!(vk.verify_prehash(&twice, &sig).is_err());
    assert!(vk
        .verify_prehash(&approval::hash(&req.encode()), &sig)
        .is_err());
    assert_eq!(a.tier(), ApproverTier::Software);
}

#[test]
fn a_high_s_signature_is_refused() {
    let team = approvers(&["alice", "bob"]);
    let roster = roster_of(1, 2, &[&team[0], &team[1]], &[]);
    let mut req = fixed_request(ApprovalAction::PolicyApply);
    req.store_id = STORE;
    req.roster_epoch = 1;
    let mut sigs: Vec<ApprovalSig> = team.iter().map(|a| a.approve(&req).unwrap()).collect();
    let now = 1_100;
    let ok = Bundle {
        request: req.encode(),
        payload: vec![],
        sigs: sigs.clone(),
    };
    verify_bundle(&ok, &roster, now, Default::default()).unwrap();
    // Flip alice's s to n - s: valid ECDSA, but not low-S.
    let s = Signature::from_slice(&sigs[0].signature).unwrap();
    let (r, s) = s.split_scalars();
    let high = Signature::from_scalars(r, -*s).unwrap();
    assert_ne!(high.normalize_s(), high);
    sigs[0].signature.copy_from_slice(&high.to_bytes());
    let bad = Bundle { sigs, ..ok };
    assert_eq!(
        verify_bundle(&bad, &roster, now, Default::default()).unwrap_err(),
        ApprovalFault::BadSignature
    );
}

#[test]
fn a_software_approver_keeps_its_key_in_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alice.key");
    let a = SoftwareApprover::generate("alice").unwrap();
    a.save(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(a.save(&path).is_err(), "never overwrites a key");
    let b = SoftwareApprover::load("alice", &path).unwrap();
    assert_eq!(a.public_key(), b.public_key());
    assert_eq!(b.tier(), ApproverTier::Software);
    std::fs::write(dir.path().join("bad.key"), "not hex").unwrap();
    assert!(SoftwareApprover::load("x", &dir.path().join("bad.key")).is_err());
}

// ---- the roster --------------------------------------------------------------

#[test]
fn a_roster_is_validated_and_canonical() {
    let t = approvers(&["alice", "bob", "carol"]);
    let r = roster_of(1, 2, &[&t[0], &t[1], &t[2]], &[]);
    assert_eq!(Roster::decode(&r.encode()).unwrap(), r);
    let mut m1 = r.clone();
    m1.threshold = 1;
    assert_eq!(m1.validate(), Err(ApprovalFault::BadRoster));
    let mut m4 = r.clone();
    m4.threshold = 4;
    assert_eq!(m4.validate(), Err(ApprovalFault::BadRoster));
    let mut dup_key = r.clone();
    dup_key.entries[1].public_key = dup_key.entries[0].public_key;
    assert_eq!(dup_key.validate(), Err(ApprovalFault::BadRoster));
    let mut unsorted = r.clone();
    unsorted.entries.swap(0, 1);
    assert_eq!(unsorted.validate(), Err(ApprovalFault::BadRoster));
    let mut dup_id = r.clone();
    dup_id.entries[1].id = dup_id.entries[0].id.clone();
    assert_eq!(dup_id.validate(), Err(ApprovalFault::BadRoster));
    let mut bad_point = r.clone();
    bad_point.entries[0].public_key = [4; 65];
    assert_eq!(bad_point.validate(), Err(ApprovalFault::BadRoster));
    // Revoked entries do not count toward M.
    let revoked = roster_of(1, 3, &[&t[0], &t[1], &t[2]], &["carol"]);
    assert_eq!(revoked.validate(), Err(ApprovalFault::BadRoster));
}

#[test]
fn a_hardware_entry_is_refused_because_no_hardware_adapter_exists() {
    let t = approvers(&["alice", "bob"]);
    let mut r = roster_of(1, 2, &[&t[0], &t[1]], &[]);
    r.entries[0].tier = ApproverTier::Hardware;
    assert_eq!(r.validate(), Err(ApprovalFault::HardwareUnsupported));
    assert_eq!(
        Roster::decode(&r.encode()).unwrap_err(),
        ApprovalFault::HardwareUnsupported
    );
}

// ---- bootstrap, policy updates, quorum ---------------------------------------

#[test]
fn bootstrap_needs_every_approver_to_prove_possession() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    let all = [&t[0], &t[1], &t[2]];
    let roster = roster_of(1, 2, &all, &[]);
    let s = spec(ApprovalAction::RosterChange, roster.encode());
    // N - 1 signatures: refused, and no roster exists.
    let req = rt.approval_request(ADMIN, &s).unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &bundle(&req, &s.payload, &all[..2]))
            .unwrap_err(),
        fault(ApprovalFault::BelowQuorum)
    );
    assert_eq!(rt.roster().unwrap(), None);
    // All of them: enrolled at roster epoch 1.
    let out = rt
        .approval_execute(ADMIN, &bundle(&req, &s.payload, &all))
        .unwrap();
    assert_eq!(out.roster_epoch, 1);
    assert_eq!(rt.roster().unwrap().unwrap(), roster);
}

#[test]
fn a_team_policy_applies_with_m_of_n_and_records_software() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    // The plain call can no longer apply a team policy or any policy.
    assert_eq!(
        rt.apply_policy(ADMIN, &team_policy(2, 1, "x").encode())
            .unwrap_err(),
        Refusal::QuorumRequired
    );
    let out = apply_team_policy(&rt, 2, "x", &[&t[0], &t[2]]).unwrap();
    assert_eq!(out.policy_epoch, 2);
    assert_eq!(out.tier, ApproverTier::Software);
    assert_eq!(out.signers, vec!["alice".to_string(), "carol".to_string()]);
    assert_eq!(policy_epoch(&rt), 2);
    assert_eq!(
        rt.apply_policy(ADMIN, &team_policy(3, 1, "y").encode())
            .unwrap_err(),
        Refusal::QuorumRequired,
        "once a team policy governs, the bundle is the only path"
    );
    // The journal and the signed audit record name the tier: software.
    drop(rt);
    let evs = e.journal_events();
    let rec = evs
        .iter()
        .filter_map(|ev| match ev {
            Event::TeamApproval {
                kind,
                tier,
                signers,
                ..
            } if *kind == 1 => Some((*tier, *signers)),
            _ => None,
        })
        .next()
        .unwrap();
    assert_eq!(rec, (ApproverTier::Software as u8, 2));
    let audits: Vec<_> = e
        .audit()
        .into_iter()
        .filter(|a| a.action == AuditAction::TeamApproval as u8)
        .collect();
    assert_eq!(audits.len(), 2, "bootstrap and policy");
    assert!(audits
        .iter()
        .all(|a| a.outcome == OUTCOME_ALLOWED_SOFTWARE_APPROVERS));
    // A crash and a restart rebuild the roster, the policy and the ledger.
    let rt = e.reopen();
    assert_eq!(policy_epoch(&rt), 2);
    assert_eq!(rt.roster().unwrap().unwrap().epoch, 1);
    rt.verify_audit().unwrap();
}

#[test]
fn defeat_one_share_missing_is_refused_and_the_defeat_run_applies_it() {
    let t = approvers(&["alice", "bob", "carol"]);
    // Real run: 2-of-3 policy, one signature only.
    let e = env();
    let rt = e.fresh();
    bootstrap(&rt, &t, 2);
    assert_eq!(
        apply_team_policy(&rt, 2, "x", &[&t[0]]).unwrap_err(),
        fault(ApprovalFault::BelowQuorum)
    );
    assert_eq!(policy_epoch(&rt), 1, "nothing was applied");
    // Defeat run: with the quorum check turned down to one signer, the same
    // bundle applies. The test detects the missing check.
    let mut d = env();
    d.defeat_quorum = true;
    let rt = d.fresh();
    bootstrap(&rt, &t, 2);
    assert!(apply_team_policy(&rt, 2, "x", &[&t[0]]).is_ok());
    assert_eq!(policy_epoch(&rt), 2);
}

#[test]
fn the_same_approver_twice_counts_once() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    assert_eq!(
        apply_team_policy(&rt, 2, "x", &[&t[0], &t[0]]).unwrap_err(),
        fault(ApprovalFault::BelowQuorum)
    );
}

#[test]
fn a_bundle_is_refused_for_mixed_hashes_altered_payload_and_bad_signers() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let outsider = SoftwareApprover::generate("mallory").unwrap();
    let roster_epoch = 1;
    let payload = team_policy(2, roster_epoch, "x").encode();
    let s = spec(ApprovalAction::PolicyApply, payload.clone());
    let req_bytes = rt.approval_request(ADMIN, &s).unwrap();
    let req = ApprovalRequest::decode(&req_bytes).unwrap();
    let ok_sigs: Vec<ApprovalSig> = vec![t[0].approve(&req).unwrap(), t[1].approve(&req).unwrap()];
    let make = |sigs: Vec<ApprovalSig>, payload: &[u8]| {
        Bundle {
            request: req_bytes.clone(),
            payload: payload.to_vec(),
            sigs,
        }
        .encode()
    };
    // A signature over another request.
    let other = rt
        .approval_request(
            ADMIN,
            &spec(ApprovalAction::PolicyApply, team_policy(2, 1, "y").encode()),
        )
        .unwrap();
    let other_sig = t[1]
        .approve(&ApprovalRequest::decode(&other).unwrap())
        .unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &make(vec![ok_sigs[0].clone(), other_sig], &payload))
            .unwrap_err(),
        fault(ApprovalFault::MixedRequest)
    );
    // The payload altered after signing.
    let altered = team_policy(2, 1, "evil").encode();
    assert_eq!(
        rt.approval_execute(ADMIN, &make(ok_sigs.clone(), &altered))
            .unwrap_err(),
        fault(ApprovalFault::PayloadMismatch)
    );
    // A signer the roster never enrolled.
    let mut with_outsider = ok_sigs.clone();
    with_outsider.push(outsider.approve(&req).unwrap());
    assert_eq!(
        rt.approval_execute(ADMIN, &make(with_outsider, &payload))
            .unwrap_err(),
        fault(ApprovalFault::UnknownApprover)
    );
    // A flipped signature bit.
    let mut flipped = ok_sigs.clone();
    flipped[1].signature[10] ^= 1;
    assert_eq!(
        rt.approval_execute(ADMIN, &make(flipped, &payload))
            .unwrap_err(),
        fault(ApprovalFault::BadSignature)
    );
    // An enrolled id with a different key.
    let mut rekeyed = ok_sigs.clone();
    rekeyed[1] = SoftwareApprover::from_key("bob", crate::keys::random_signing_key().unwrap())
        .approve(&req)
        .unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &make(rekeyed, &payload))
            .unwrap_err(),
        fault(ApprovalFault::RevokedOrWrongKey)
    );
    // Nothing was applied or consumed by any refusal: the good bundle works.
    assert_eq!(policy_epoch(&rt), 1);
    assert!(rt.approval_execute(ADMIN, &make(ok_sigs, &payload)).is_ok());
}

#[test]
fn the_requester_cannot_sign_its_own_request() {
    let e = env();
    let mut c = e.cfg();
    c.admins.insert(ADMIN + 1);
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &dev_policy(1).encode()).unwrap();
    let t = approvers(&[&requester_of(ADMIN), "bob", "carol"]);
    // Another administrator enrols the roster, since this one is an approver.
    let refs: Vec<&SoftwareApprover> = t.iter().collect();
    let r = spec(
        ApprovalAction::RosterChange,
        roster_of(1, 2, &refs, &[]).encode(),
    );
    let req = rt.approval_request(ADMIN + 1, &r).unwrap();
    rt.approval_execute(ADMIN + 1, &bundle(&req, &r.payload, &refs))
        .unwrap();
    // The requester is the peer's kernel identity, not a caller string:
    // an approver enrolled as that identity cannot approve the request.
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    assert_eq!(
        ApprovalRequest::decode(&req).unwrap().requester_id,
        requester_of(ADMIN)
    );
    assert_eq!(
        rt.approval_execute(ADMIN, &bundle(&req, &s.payload, &[&t[0], &t[1]]))
            .unwrap_err(),
        fault(ApprovalFault::SelfApproval)
    );
}

#[test]
fn only_an_administrator_requests_or_executes() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob"]);
    let roster = roster_of(1, 2, &[&t[0], &t[1]], &[]);
    let s = spec(ApprovalAction::RosterChange, roster.encode());
    assert_eq!(
        rt.approval_request(OUTSIDER, &s).unwrap_err(),
        Refusal::Unauthorized
    );
    let req = rt.approval_request(ADMIN, &s).unwrap();
    assert_eq!(
        rt.approval_execute(OUTSIDER, &bundle(&req, &s.payload, &[&t[0], &t[1]]))
            .unwrap_err(),
        Refusal::Unauthorized
    );
}

// ---- replay, restart ---------------------------------------------------------

#[test]
fn a_consumed_bundle_cannot_replay_not_even_after_a_restart() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let b = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    rt.approval_execute(ADMIN, &b).unwrap();
    // A second request on the same operation ID is a replay. The same
    // request again is a retry: see `team_pending_tests.rs`.
    let mut other = ApprovalRequest::decode(&req).unwrap();
    other.nonce = [7; 32];
    let other_bundle = Bundle {
        request: other.encode(),
        payload: s.payload.clone(),
        sigs: vec![t[0].approve(&other).unwrap(), t[1].approve(&other).unwrap()],
    }
    .encode();
    assert_eq!(
        rt.approval_execute(ADMIN, &other_bundle).unwrap_err(),
        fault(ApprovalFault::Replayed)
    );
    drop(rt);
    let rt = e.reopen();
    assert_eq!(
        rt.approval_execute(ADMIN, &other_bundle).unwrap_err(),
        fault(ApprovalFault::Replayed),
        "the consumed set is journaled"
    );
    assert_eq!(policy_epoch(&rt), 2);
}

#[test]
fn a_bundle_for_a_request_core_never_made_is_refused() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let mut forged = fixed_request(ApprovalAction::PolicyApply);
    forged.store_id = STORE;
    forged.store_incarnation = 1;
    forged.roster_epoch = 1;
    forged.policy_epoch = 1;
    forged.issued_at = 10_000;
    forged.expires_at = 10_100;
    let b = Bundle {
        request: forged.encode(),
        payload: vec![],
        sigs: vec![
            t[0].approve(&forged).unwrap(),
            t[1].approve(&forged).unwrap(),
        ],
    }
    .encode();
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::NotPending)
    );
}

// ---- state binding (AR-03) ---------------------------------------------------

fn vault_with_key(rt: &Runtime) {
    rt.init_vault(ADMIN).unwrap();
    rt.import_new_secret(
        ADMIN,
        1000,
        "/team/key",
        1,
        "prov-a",
        Zeroizing::new(b"v1-secret".to_vec()),
    )
    .unwrap();
}

fn export_spec(recipient: [u8; 32]) -> TeamRequestSpec {
    TeamRequestSpec {
        target: "/team/key".into(),
        recipient_key_hash: Some(recipient),
        ..spec(ApprovalAction::Export, vec![])
    }
}

#[test]
fn an_export_ceremony_binds_the_version_state_and_recipient() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    vault_with_key(&rt);
    let recipient = approval::hash(b"recipient-public-key");
    let out = run(&rt, export_spec(recipient), &[&t[1], &t[2]]).unwrap();
    assert_eq!(out.tier, ApproverTier::Software);
    assert_eq!(
        out.export.unwrap(),
        ExportGrant {
            path: "/team/key".into(),
            version: 1,
            recipient_key_hash: recipient
        }
    );
    // A request with a recipient swapped after signing no longer matches the
    // signatures: the request hash differs.
    let req_bytes = rt.approval_request(ADMIN, &export_spec(recipient)).unwrap();
    let signed = ApprovalRequest::decode(&req_bytes).unwrap();
    let mut swapped = signed.clone();
    swapped.recipient_key_hash = Some(approval::hash(b"attacker-key"));
    let b = Bundle {
        request: swapped.encode(),
        payload: vec![],
        sigs: vec![
            t[0].approve(&signed).unwrap(),
            t[1].approve(&signed).unwrap(),
        ],
    }
    .encode();
    let err = rt.approval_execute(ADMIN, &b).unwrap_err();
    assert!(
        matches!(
            err,
            Refusal::Approval(ApprovalFault::NotPending | ApprovalFault::MixedRequest)
        ),
        "{err:?}"
    );
    // A request with no recipient, or a path with no secret, is not created.
    let mut no_recipient = export_spec(recipient);
    no_recipient.recipient_key_hash = None;
    assert_eq!(
        rt.approval_request(ADMIN, &no_recipient).unwrap_err(),
        fault(ApprovalFault::BadPayload)
    );
    let mut missing = export_spec(recipient);
    missing.target = "/team/absent".into();
    assert_eq!(
        rt.approval_request(ADMIN, &missing).unwrap_err(),
        fault(ApprovalFault::BadPayload)
    );
    drop(rt);
    let audits = e.audit();
    assert!(audits
        .iter()
        .any(|a| a.action == AuditAction::TeamApproval as u8
            && a.outcome == OUTCOME_ALLOWED_SOFTWARE_APPROVERS));
}

#[test]
fn an_export_approved_at_version_one_fails_after_version_two_exists() {
    // The AR-03 counterexample of ADR 0001: approve the export at one
    // version, activate the next version by another operation, execute the
    // old bundle: `stale_precondition`, no export, nothing consumed.
    for defeat in [false, true] {
        let mut e = env();
        e.defeat_stale = defeat;
        let rt = e.fresh();
        let t = approvers(&["alice", "bob", "carol"]);
        bootstrap(&rt, &t, 2);
        vault_with_key(&rt);
        let recipient = approval::hash(b"recipient");
        let s = export_spec(recipient);
        let req = rt.approval_request(ADMIN, &s).unwrap();
        let b = bundle(&req, &[], &[&t[0], &t[1]]);
        rt.import_secret(
            ADMIN,
            1000,
            "/team/key",
            1,
            "prov-a",
            Zeroizing::new(b"v2-secret".to_vec()),
        )
        .unwrap();
        let result = rt.approval_execute(ADMIN, &b);
        if defeat {
            assert!(result.is_ok(), "the defeat run exports a stale version");
        } else {
            assert_eq!(result.unwrap_err(), fault(ApprovalFault::StalePrecondition));
            drop(rt);
            let consumed = e
                .journal_events()
                .iter()
                .filter(|ev| matches!(ev, Event::TeamApproval { kind: 3, .. }))
                .count();
            assert_eq!(consumed, 0, "a stale bundle consumes nothing");
            // A new request at the new version works.
            let rt = e.reopen();
            let out = run(&rt, export_spec(recipient), &[&t[0], &t[1]]).unwrap();
            assert_eq!(out.export.unwrap().version, 2);
        }
    }
}

#[test]
fn a_stale_policy_or_roster_epoch_makes_a_pending_request_stale() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let s = spec(
        ApprovalAction::PolicyApply,
        team_policy(3, 1, "slow").encode(),
    );
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let slow = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    // Another approved change lands first (policy epoch 2).
    apply_team_policy(&rt, 2, "fast", &[&t[0], &t[1]]).unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &slow).unwrap_err(),
        fault(ApprovalFault::StalePrecondition)
    );
    assert_eq!(policy_epoch(&rt), 2);
}

#[test]
fn two_approved_changes_of_one_base_apply_exactly_once() {
    let e = env();
    let rt = Arc::new(e.fresh());
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let mut bundles = Vec::new();
    for tag in ["left", "right"] {
        let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, tag).encode());
        let req = rt.approval_request(ADMIN, &s).unwrap();
        bundles.push(bundle(&req, &s.payload, &[&t[0], &t[1]]));
    }
    let gate = Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = bundles
        .into_iter()
        .map(|b| {
            let rt = Arc::clone(&rt);
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                gate.wait();
                rt.approval_execute(ADMIN, &b)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    let loser = results.into_iter().find_map(|r| r.err()).unwrap();
    assert_eq!(loser, fault(ApprovalFault::StalePrecondition));
    assert_eq!(policy_epoch(&rt), 2);
}

// ---- clocks ------------------------------------------------------------------

#[test]
fn the_time_window_has_no_grace_and_bounds_skew_and_validity() {
    let mut r = fixed_request(ApprovalAction::PolicyApply);
    r.issued_at = 1_000;
    r.expires_at = 1_300;
    assert_eq!(check_window(&r, 1_299), Ok(()));
    assert_eq!(check_window(&r, 1_300), Err(ApprovalFault::Expired));
    assert_eq!(check_window(&r, 1_000 - MAX_FUTURE_SKEW_SECS), Ok(()));
    assert_eq!(
        check_window(&r, 1_000 - MAX_FUTURE_SKEW_SECS - 1),
        Err(ApprovalFault::BadWindow)
    );
    r.expires_at = 1_000 + MAX_VALIDITY_SECS;
    assert_eq!(check_window(&r, 1_000), Ok(()));
    r.expires_at += 1;
    assert_eq!(check_window(&r, 1_000), Err(ApprovalFault::BadWindow));
    r.expires_at = r.issued_at;
    assert_eq!(check_window(&r, 1_000), Err(ApprovalFault::BadWindow));
}

#[test]
fn an_expired_request_is_refused_and_a_long_validity_is_not_created() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let mut long = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    long.validity_secs = MAX_VALIDITY_SECS + 1;
    assert_eq!(
        rt.approval_request(ADMIN, &long).unwrap_err(),
        fault(ApprovalFault::BadWindow)
    );
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let b = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    e.advance(300);
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::Expired)
    );
    assert_eq!(policy_epoch(&rt), 1);
}

#[test]
fn a_clock_set_back_refuses_and_a_frozen_wall_clock_still_expires_by_monotonic_deadline() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    // A wall clock that only a human can hold still: the monotonic deadline
    // of a 1-second request expires it anyway.
    let mut s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    s.validity_secs = 1;
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let b = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    std::thread::sleep(std::time::Duration::from_millis(1_150));
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::Expired)
    );
    // Backwards wall clock: refused by the runtime's rollback rule.
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let b = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    e.time.store(5_000, Ordering::SeqCst);
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        Refusal::ClockRollback
    );
    assert_eq!(policy_epoch(&rt), 1);
}

// ---- roster changes ----------------------------------------------------------

#[test]
fn a_roster_change_needs_the_quorum_and_a_possession_proof_from_each_new_key() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let dave = SoftwareApprover::generate("dave").unwrap();
    let all = [&t[0], &t[1], &t[2], &dave];
    let next = roster_of(2, 2, &all, &[]);
    let s = spec(ApprovalAction::RosterChange, next.encode());
    // Quorum alone: dave never proved possession of his key.
    let req = rt.approval_request(ADMIN, &s).unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &bundle(&req, &s.payload, &[&t[0], &t[1]]))
            .unwrap_err(),
        fault(ApprovalFault::PossessionMissing)
    );
    // Dave alone is not a quorum.
    let req = rt.approval_request(ADMIN, &s).unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &bundle(&req, &s.payload, &[&t[0], &dave]))
            .unwrap_err(),
        fault(ApprovalFault::BelowQuorum)
    );
    // Quorum plus the proof.
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let out = rt
        .approval_execute(ADMIN, &bundle(&req, &s.payload, &[&t[0], &t[1], &dave]))
        .unwrap();
    assert_eq!(out.roster_epoch, 2);
    assert_eq!(out.signers.len(), 2, "the proof does not count toward M");
    assert_eq!(rt.roster().unwrap().unwrap(), next);
    drop(rt);
    assert_eq!(e.reopen().roster().unwrap().unwrap(), next);
}

#[test]
fn a_revoked_approver_no_longer_counts_and_m_is_never_lowered_silently() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let revoke_bob = roster_of(2, 2, &[&t[0], &t[1], &t[2]], &["bob"]);
    let out = run(
        &rt,
        spec(ApprovalAction::RosterChange, revoke_bob.encode()),
        &[&t[0], &t[1]],
    )
    .unwrap();
    assert_eq!(out.roster_epoch, 2);
    // Bob's signature is now refused.
    assert_eq!(
        apply_team_policy(&rt, 2, "x", &[&t[0], &t[1]]).unwrap_err(),
        fault(ApprovalFault::RevokedOrWrongKey)
    );
    assert!(apply_team_policy(&rt, 2, "x", &[&t[0], &t[2]]).is_ok());
    // Revoking another would leave fewer active approvers than M: the
    // roster itself is invalid, so the request is not even created.
    let too_few = roster_of(3, 2, &[&t[0], &t[1], &t[2]], &["bob", "carol"]);
    assert_eq!(
        rt.approval_request(ADMIN, &spec(ApprovalAction::RosterChange, too_few.encode()))
            .unwrap_err(),
        fault(ApprovalFault::BadRoster)
    );
}

#[test]
fn a_request_made_before_a_roster_change_is_stale_after_it() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let b = bundle(&req, &s.payload, &[&t[0], &t[1]]);
    let roster2 = roster_of(2, 3, &[&t[0], &t[1], &t[2]], &[]);
    run(
        &rt,
        spec(ApprovalAction::RosterChange, roster2.encode()),
        &[&t[0], &t[1]],
    )
    .unwrap();
    assert_eq!(
        rt.approval_execute(ADMIN, &b).unwrap_err(),
        fault(ApprovalFault::RosterEpochMismatch)
    );
}

// ---- the rendering an approver reads -----------------------------------------

#[test]
fn the_approver_view_shows_every_field_and_checks_the_payload() {
    let req = fixed_request(ApprovalAction::Export);
    let shown = render_request(&req, &[]).unwrap();
    for field in [
        "action: Export",
        "target: /team/key",
        "target_version: 7",
        "expected_base_hash:",
        "payload_hash:",
        "requester: ops",
        "store_incarnation: 3",
        "policy_epoch: 5",
        "roster_epoch: 2",
        "issued_at: 1000",
        "expires_at: 1300",
        "recipient_key_hash: 0606",
    ] {
        assert!(shown.contains(field), "missing {field}\n{shown}");
    }
    assert_eq!(
        render_request(&req, b"other bytes").unwrap_err(),
        ApprovalFault::PayloadMismatch
    );
}

// ---- restore drill -----------------------------------------------------------

/// Backs `rt` up and restores it into a new directory, with the KEK from
/// separate custody. `defeat` drops the team carry-over.
fn restore_of(
    src: &Env,
    rt: &Runtime,
    defeat: bool,
) -> (Env, Runtime, crate::runtime::RestoreReport) {
    let backup = src.dir.path().join("backup.vault");
    let info = rt.backup_vault(ADMIN, &backup).unwrap();
    let dst = env();
    std::fs::create_dir(dst.dir.path().join("kek")).unwrap();
    std::fs::set_permissions(
        dst.dir.path().join("kek"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::copy(
        src.dir.path().join("kek/software.kek"),
        dst.dir.path().join("kek/software.kek"),
    )
    .unwrap();
    let mut cfg = dst.cfg();
    cfg.defeat_restore_team_carry = defeat;
    let (rt, report) = Runtime::restore(
        cfg,
        &backup,
        RestoreRequest {
            uid: ADMIN,
            evidence: FencingEvidence::DevelopmentUnfenced,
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
    (dst, rt, report)
}

/// A team store with a roster, a team policy at epoch 2 and a vault.
fn team_store(src: &Env) -> (Runtime, Vec<SoftwareApprover>) {
    let rt = src.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    vault_with_key(&rt);
    apply_team_policy(&rt, 2, "x", &[&t[0], &t[1]]).unwrap();
    (rt, t)
}

#[test]
fn a_restore_keeps_team_mode_and_refuses_a_non_team_policy() {
    let src = env();
    let (rt, t) = team_store(&src);
    let roster = rt.roster().unwrap().unwrap();
    // Approved but not yet executed, in incarnation 1.
    let s = export_spec(approval::hash(b"recipient"));
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let old_bundle = bundle(&req, &[], &[&t[0], &t[2]]);
    let (_dst, rt, report) = restore_of(&src, &rt, false);
    assert_eq!(report.new_incarnation, 2);
    rt.confirm_reconcile(RESPONDER).unwrap();
    // The roster came back unchanged.
    assert_eq!(rt.roster().unwrap().unwrap(), roster);
    // One administrator cannot drop the quorum requirement: a development
    // policy, a newer epoch, or a team policy by the plain call, all refused.
    for p in [dev_policy(3), dev_policy(1), team_policy(3, 1, "y")] {
        assert_eq!(
            rt.apply_policy(ADMIN, &p.encode()).unwrap_err(),
            Refusal::QuorumRequired
        );
    }
    // The old incarnation's bundle names incarnation 1.
    assert_eq!(
        rt.approval_execute(ADMIN, &old_bundle).unwrap_err(),
        Refusal::IncarnationMismatch
    );
    // The quorum path works in the new incarnation, and one share is not
    // enough there either.
    assert_eq!(policy_epoch(&rt), 2);
    assert_eq!(
        apply_team_policy(&rt, 3, "y", &[&t[0]]).unwrap_err(),
        fault(ApprovalFault::BelowQuorum)
    );
    let out = apply_team_policy(&rt, 3, "y", &[&t[1], &t[2]]).unwrap();
    assert_eq!(out.policy_epoch, 3);
    assert_eq!(policy_epoch(&rt), 3);
}

#[test]
fn defeat_without_the_carry_over_a_development_policy_applies_after_restore() {
    let src = env();
    let (rt, _t) = team_store(&src);
    let (_dst, rt, _report) = restore_of(&src, &rt, true);
    rt.confirm_reconcile(RESPONDER).unwrap();
    // The bypass the review found: no roster, no policy, and one
    // administrator applies a non-team policy.
    assert_eq!(rt.roster().unwrap(), None);
    assert_eq!(rt.apply_policy(ADMIN, &dev_policy(1).encode()), Ok(1));
}

#[test]
fn restored_team_mode_survives_a_restart_by_replay() {
    let src = env();
    let (rt, t) = team_store(&src);
    let roster = rt.roster().unwrap().unwrap();
    let (dst, rt, _report) = restore_of(&src, &rt, false);
    rt.confirm_reconcile(RESPONDER).unwrap();
    drop(rt);
    // The journal records the carry-over.
    let carried = dst
        .journal_events()
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                Event::TeamCarried {
                    prior_incarnation: 1,
                    ..
                }
            )
        })
        .count();
    assert_eq!(carried, 1);
    // A restart rebuilds the roster and the team policy from the journal.
    let rt = dst.reopen();
    assert_eq!(rt.roster().unwrap().unwrap(), roster);
    assert_eq!(policy_epoch(&rt), 2);
    assert_eq!(
        rt.apply_policy(ADMIN, &dev_policy(5).encode()).unwrap_err(),
        Refusal::QuorumRequired
    );
    // A change after the restore is journaled and replayed on top of it.
    apply_team_policy(&rt, 3, "z", &[&t[0], &t[1]]).unwrap();
    drop(rt);
    let rt = dst.reopen();
    assert_eq!(policy_epoch(&rt), 3);
}

#[test]
fn a_second_restore_keeps_team_mode_and_a_roster_change_is_carried() {
    let src = env();
    let (rt, t) = team_store(&src);
    // Revoke carol: roster epoch 2. The team policy names roster epoch 1, so
    // a new policy for epoch 2 follows.
    let refs: Vec<&SoftwareApprover> = t.iter().collect();
    let r2 = roster_of(2, 2, &refs, &["carol"]);
    run(
        &rt,
        spec(ApprovalAction::RosterChange, r2.encode()),
        &[&t[0], &t[1]],
    )
    .unwrap();
    apply_team_policy(&rt, 3, "w", &[&t[0], &t[1]]).unwrap();
    let (dst, rt, _) = restore_of(&src, &rt, false);
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.roster().unwrap().unwrap().epoch, 2);
    assert_eq!(policy_epoch(&rt), 3);
    // Carol is revoked: her signature is refused after the restore.
    assert_eq!(
        apply_team_policy(&rt, 4, "v", &[&t[0], &t[2]]).unwrap_err(),
        fault(ApprovalFault::RevokedOrWrongKey)
    );
    // A second restore of the restored store still carries the team.
    let (_dst2, rt2, report) = restore_of(&dst, &rt, false);
    assert_eq!(report.new_incarnation, 3);
    rt2.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        rt2.apply_policy(ADMIN, &dev_policy(9).encode())
            .unwrap_err(),
        Refusal::QuorumRequired
    );
}

#[test]
fn a_roster_enrolled_before_the_vault_exists_is_carried() {
    let src = env();
    let rt = src.fresh();
    let t = approvers(&["alice", "bob"]);
    bootstrap(&rt, &t, 2);
    apply_team_policy(&rt, 2, "x", &[&t[0], &t[1]]).unwrap();
    // The vault comes after the team: init stamps the anchor.
    vault_with_key(&rt);
    let (_dst, rt, _) = restore_of(&src, &rt, false);
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        rt.apply_policy(ADMIN, &dev_policy(3).encode()).unwrap_err(),
        Refusal::QuorumRequired
    );
}

#[test]
fn a_roster_without_a_team_policy_is_carried_and_a_development_policy_still_applies() {
    let src = env();
    let rt = src.fresh();
    let t = approvers(&["alice", "bob"]);
    bootstrap(&rt, &t, 2);
    vault_with_key(&rt);
    let (_dst, rt, _) = restore_of(&src, &rt, false);
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.roster().unwrap().unwrap().epoch, 1);
    // No team policy governed, so no team mode to keep.
    assert_eq!(rt.apply_policy(ADMIN, &dev_policy(1).encode()), Ok(1));
}

#[test]
fn a_store_that_never_had_a_roster_restores_as_before() {
    let src = env();
    let rt = src.fresh();
    vault_with_key(&rt);
    let (_dst, rt, _) = restore_of(&src, &rt, false);
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(rt.roster().unwrap(), None);
    assert_eq!(rt.apply_policy(ADMIN, &dev_policy(1).encode()), Ok(1));
}

#[test]
fn a_backup_whose_sealed_team_anchor_is_invalid_is_not_restored() {
    let src = env();
    let (rt, _t) = team_store(&src);
    let backup = src.dir.path().join("backup.vault");
    rt.backup_vault(ADMIN, &backup).unwrap();
    drop(rt);
    // Re-seal the backup with an anchor naming a policy that is not a team
    // policy of this roster. Only a holder of the KEK can do this.
    let seal = crate::seal::SoftwareSeal::open(&src.dir.path().join("kek")).unwrap();
    let (mut v, _) = Vault::decode(&std::fs::read(&backup).unwrap(), &seal).unwrap();
    let mut anchor = v.team.clone().unwrap();
    anchor.policy = Some(dev_policy(2).encode());
    v.team = Some(anchor);
    let (bytes, hash) = v.encode(&seal).unwrap();
    let bad = src.dir.path().join("bad.vault");
    std::fs::write(&bad, bytes).unwrap();
    let dst = env();
    std::fs::create_dir(dst.dir.path().join("kek")).unwrap();
    std::fs::set_permissions(
        dst.dir.path().join("kek"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::copy(
        src.dir.path().join("kek/software.kek"),
        dst.dir.path().join("kek/software.kek"),
    )
    .unwrap();
    let err = Runtime::restore(
        dst.cfg(),
        &bad,
        RestoreRequest {
            uid: ADMIN,
            evidence: FencingEvidence::DevelopmentUnfenced,
            freshness: Freshness::Checkpoint {
                incarnation: v.incarnation,
                counter: v.counter,
                manifest_hash: hash,
            },
            prior_latch: PriorLatch::Unavailable,
            prior_seal_instance: None,
        },
    )
    .map(|_| ())
    .unwrap_err();
    assert_eq!(err, Refusal::Vault(VaultFault::Corrupt));
    assert!(!dst.cfg().journal_path().exists());
}

#[test]
fn replay_refuses_carried_team_state_over_existing_state() {
    let t = approvers(&["alice", "bob"]);
    let refs: Vec<&SoftwareApprover> = t.iter().collect();
    let roster = roster_of(1, 2, &refs, &[]).encode();
    let carried = Event::TeamCarried {
        time: 1,
        prior_incarnation: 1,
        roster,
        policy: Vec::new(),
    };
    let mut r = Replay::new();
    r.apply(
        &Event::Bootstrap {
            store_id: STORE,
            incarnation: 2,
            time: 1,
        },
        None,
    )
    .unwrap();
    r.apply(&carried, None).unwrap();
    assert!(r.apply(&carried, None).is_err());
    // A carried policy that is not a team policy of the roster is corrupt.
    let mut r = Replay::new();
    r.apply(
        &Event::Bootstrap {
            store_id: STORE,
            incarnation: 2,
            time: 1,
        },
        None,
    )
    .unwrap();
    let Event::TeamCarried { roster, .. } = carried else {
        unreachable!()
    };
    let bad = Event::TeamCarried {
        time: 1,
        prior_incarnation: 1,
        roster,
        policy: dev_policy(2).encode(),
    };
    assert!(r.apply(&bad, None).is_err());
}

// ---- tier ---------------------------------------------------------------------

#[test]
fn a_software_bundle_never_claims_hardware() {
    let t = approvers(&["alice", "bob"]);
    let roster = roster_of(1, 2, &[&t[0], &t[1]], &[]);
    let mut req = fixed_request(ApprovalAction::PolicyApply);
    req.store_id = STORE;
    req.roster_epoch = 1;
    let b = Bundle {
        request: req.encode(),
        payload: vec![],
        sigs: t.iter().map(|a| a.approve(&req).unwrap()).collect(),
    };
    let v = verify_bundle(&b, &roster, 1_100, Default::default()).unwrap();
    assert_eq!(v.tier, ApproverTier::Software);
    assert_ne!(v.tier, ApproverTier::Hardware);
}

// ---- findings of the independent crypto review --------------------------------

#[test]
fn a_rekeyed_approver_must_prove_the_new_key_not_just_sign_with_the_old_one() {
    for defeat_proof in [false, true] {
        let e = env();
        let rt = e.fresh();
        let t = approvers(&["alice", "bob", "carol"]);
        bootstrap(&rt, &t, 2);
        let new_bob = SoftwareApprover::generate("bob").unwrap();
        let next = roster_of(2, 2, &[&t[0], &new_bob, &t[2]], &[]);
        let s = spec(ApprovalAction::RosterChange, next.encode());
        // Bob signs with the OLD key only: quorum, but no proof of the new key.
        let req = rt.approval_request(ADMIN, &s).unwrap();
        let by: Vec<&SoftwareApprover> = if defeat_proof {
            vec![&t[0], &new_bob]
        } else {
            vec![&t[0], &t[1]]
        };
        let r = rt.approval_execute(ADMIN, &bundle(&req, &s.payload, &by));
        if defeat_proof {
            // The new key signs: that is the proof, and alice is the quorum
            // together with carol below. Alice and the new key alone are one
            // current approver short.
            assert_eq!(r.unwrap_err(), fault(ApprovalFault::BelowQuorum));
        } else {
            assert_eq!(r.unwrap_err(), fault(ApprovalFault::PossessionMissing));
        }
        let req = rt.approval_request(ADMIN, &s).unwrap();
        let out = rt
            .approval_execute(ADMIN, &bundle(&req, &s.payload, &[&t[0], &t[2], &new_bob]))
            .unwrap();
        assert_eq!(out.roster_epoch, 2);
    }
}

#[test]
fn identifiers_with_control_characters_are_refused_and_escaped() {
    let mut r = fixed_request(ApprovalAction::PolicyApply);
    r.target = "policy\nrecipient_key_hash: none".into();
    assert_eq!(
        ApprovalRequest::decode(&r.encode()),
        Err(ApprovalFault::Malformed)
    );
    let mut r = fixed_request(ApprovalAction::PolicyApply);
    r.requester_id = "ops\u{1b}[2J".into();
    assert_eq!(
        ApprovalRequest::decode(&r.encode()),
        Err(ApprovalFault::Malformed)
    );
    // A request that never went through decode still renders escaped.
    let mut r = fixed_request(ApprovalAction::PolicyApply);
    r.target = "a\nb".into();
    let shown = render_request(&r, &[]).unwrap();
    assert!(shown.contains("target: a\\nb"), "{shown}");
    assert_eq!(
        shown.lines().filter(|l| l.starts_with("target: ")).count(),
        1
    );
}

#[test]
fn a_key_file_another_account_can_read_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("k");
    let a = SoftwareApprover::generate("alice").unwrap();
    a.save(&path).unwrap();
    assert!(SoftwareApprover::load("alice", &path).is_ok());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(
        SoftwareApprover::load("alice", &path).err(),
        Some(ApprovalFault::Malformed)
    );
}

#[path = "team_pending_tests.rs"]
mod pending;

// ---- the wire's reads and the derived requester ------------------------------

#[test]
fn each_administrator_is_its_own_requester_and_may_not_approve_as_another() {
    let e = env();
    let mut c = e.cfg();
    let other_admin = ADMIN + 1;
    c.admins.insert(other_admin);
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &dev_policy(1).encode()).unwrap();
    let t = approvers(&[&requester_of(ADMIN), "bob", "carol"]);
    let refs: Vec<&SoftwareApprover> = t.iter().collect();
    let r = spec(
        ApprovalAction::RosterChange,
        roster_of(1, 2, &refs, &[]).encode(),
    );
    let req = rt.approval_request(other_admin, &r).unwrap();
    rt.approval_execute(other_admin, &bundle(&req, &r.payload, &refs))
        .unwrap();
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let by_other = rt.approval_request(other_admin, &s).unwrap();
    let by_admin = rt.approval_request(ADMIN, &s).unwrap();
    assert_eq!(
        ApprovalRequest::decode(&by_other).unwrap().requester_id,
        requester_of(other_admin)
    );
    assert_eq!(
        ApprovalRequest::decode(&by_admin).unwrap().requester_id,
        requester_of(ADMIN)
    );
    // The approver enrolled as the first admin may sign the other admin's
    // request, and not its own: the rule follows the kernel identity.
    assert!(rt
        .approval_execute(other_admin, &bundle(&by_other, &s.payload, &[&t[0], &t[1]]))
        .is_ok());
}

#[test]
fn pending_requests_and_the_roster_are_listed_to_an_administrator_only() {
    let e = env();
    let rt = e.fresh();
    let t = approvers(&["alice", "bob", "carol"]);
    bootstrap(&rt, &t, 2);
    assert_eq!(rt.approval_pending(ADMIN).unwrap(), Vec::new());
    let s = spec(ApprovalAction::PolicyApply, team_policy(2, 1, "x").encode());
    let req = rt.approval_request(ADMIN, &s).unwrap();
    let listed = rt.approval_pending(ADMIN).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].request, req);
    assert_eq!(listed[0].payload, s.payload);
    assert_eq!(
        rt.approval_pending(OUTSIDER).unwrap_err(),
        Refusal::Unauthorized
    );
    assert_eq!(rt.roster_for(OUTSIDER).unwrap_err(), Refusal::Unauthorized);
    assert!(rt.roster_for(ADMIN).unwrap().is_some());
    // An expired request is no longer listed.
    e.advance(301);
    assert_eq!(rt.approval_pending(ADMIN).unwrap(), Vec::new());
}

// ---- the quorum clear of incident blocks (ADR 0010) -------------------------

const SPOOL: &str = "spool";

/// Saves the block of a refused report, as the monitor entry point does.
fn save_block(rt: &Runtime, source: &str) {
    let mut g = rt.inner.lock().unwrap();
    g.deny_scope_as(4_000, crate::latch::source_scope(source), true);
}

fn blocked(rt: &Runtime, source: &str) -> bool {
    let scope = crate::latch::source_scope(source);
    rt.inner.lock().unwrap().denied.contains(&scope)
}

/// The action and outcome of each record of a clear and of a team approval.
fn clear_records(src: &Env) -> Vec<(u8, u16)> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&src.cfg().journal_path(), |_, a| {
        if let Some(a) = a {
            let r = AuditRecord::decode(&a.bytes).unwrap();
            if r.action == AuditAction::IncidentBlockClear as u8 {
                out.push((r.action, r.outcome));
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

#[test]
fn a_team_mode_clear_needs_a_quorum_of_the_roster() {
    let src = env();
    let (rt, t) = team_store(&src);
    save_block(&rt, SPOOL);
    // One administrator does not clear.
    assert_eq!(
        rt.clear_incident_blocks(ADMIN),
        Err(Refusal::QuorumRequired)
    );
    assert_eq!(
        rt.incident_clear_request(OUTSIDER, 300).err(),
        Some(Refusal::Unauthorized)
    );
    let p = rt.incident_clear_request(ADMIN, 300).unwrap();
    let shown = crate::runtime::describe_incident_clear_payload(&p.payload).unwrap();
    assert!(shown.contains("source digest "), "{shown}");
    // The request is not one `team execute` runs.
    let by_two = bundle(&p.request, &p.payload, &[&t[0], &t[2]]);
    assert!(rt.approval_execute(ADMIN, &by_two).is_err());
    // Below quorum: refused, and nothing is lifted.
    let by_one = bundle(&p.request, &p.payload, &[&t[0]]);
    assert_eq!(
        rt.clear_incident_blocks_approved(ADMIN, &by_one),
        Err(fault(ApprovalFault::BelowQuorum))
    );
    assert_eq!(
        rt.clear_incident_blocks_approved(OUTSIDER, &by_two),
        Err(Refusal::Unauthorized)
    );
    assert!(blocked(&rt, SPOOL));
    // With the quorum: lifted, once.
    let out = rt.clear_incident_blocks_approved(ADMIN, &by_two).unwrap();
    assert_eq!(out.sources.len(), 1);
    assert!(!blocked(&rt, SPOOL));
    assert_eq!(
        rt.clear_incident_blocks_approved(ADMIN, &by_two),
        Err(fault(ApprovalFault::Replayed))
    );
    assert_eq!(
        rt.incident_clear_request(ADMIN, 300).err(),
        Some(Refusal::NoIncidentBlock)
    );
    assert_eq!(
        clear_records(&src).last().map(|r| r.1),
        Some(crate::runtime::refusal_code(&fault(
            ApprovalFault::Replayed
        )))
    );
    assert!(clear_records(&src).contains(&(
        AuditAction::IncidentBlockClear as u8,
        OUTCOME_ALLOWED_SOFTWARE_APPROVERS
    )));
    // The spent bundle and the clear survive a restart.
    drop(rt);
    let rt = src.reopen();
    assert!(!blocked(&rt, SPOOL));
    assert_eq!(
        rt.clear_incident_blocks_approved(ADMIN, &by_two),
        Err(fault(ApprovalFault::Replayed))
    );
    rt.verify_audit().unwrap();
}

/// The approvers sign the blocks they read: one saved since is not theirs.
#[test]
fn a_clear_bundle_for_other_blocks_is_stale() {
    let src = env();
    let (rt, t) = team_store(&src);
    save_block(&rt, SPOOL);
    let p = rt.incident_clear_request(ADMIN, 300).unwrap();
    save_block(&rt, "later");
    let signed = bundle(&p.request, &p.payload, &[&t[0], &t[1]]);
    assert_eq!(
        rt.clear_incident_blocks_approved(ADMIN, &signed),
        Err(fault(ApprovalFault::StalePrecondition))
    );
    assert!(blocked(&rt, SPOOL) && blocked(&rt, "later"));
}

#[test]
fn defeat_a_clear_with_no_quorum_check_lifts_on_one_administrator() {
    let src = env();
    let (rt, _t) = team_store(&src);
    save_block(&rt, SPOOL);
    rt.inner.lock().unwrap().cfg.defeat_clear_quorum = true;
    assert!(rt.clear_incident_blocks(ADMIN).is_ok());
    assert!(!blocked(&rt, SPOOL));
}
