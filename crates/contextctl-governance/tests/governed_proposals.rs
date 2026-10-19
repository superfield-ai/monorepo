//! `ctx-governed-proposals`: proposal transitions with independent approvals,
//! commit-time rechecks, evidence clusters, and the outcome-feedback lineage
//! from delivery to independent evaluation (architecture §§3.1, 6, 10, 11.4).

use contextctl::retrieval::{publish_revision, Caller, RevisionDoc};
use contextctl::schema::authority::{
    ApprovalBinding, DeclassificationGrant, Principal, PrincipalKind,
};
use contextctl::schema::{
    Applicability, AuthorityClass, ChannelId, Containment, DeliveryEnvelope, DeliveryId,
    DeliveryVariant, Derivation, Digest, Disclosure, Identifier, NamespaceId, PayloadRef,
    PolicyEnvelope, PolicyId, ProposalId, ProposalStatus, Provenance, RecordId, RevisionEnvelope,
    RevisionId, SchemaVersion,
};
use contextctl::sha256_hex;
use contextctl::store::{CommitRequest, NamespaceStore, ObjectPath};
use contextctl_governance::cluster::*;
use contextctl_governance::feedback::*;
use contextctl_governance::proposals::*;
use serde_json::json;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn open(name: &str) -> (PathBuf, NamespaceStore) {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-governed-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    (dir, store)
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn person(id: &str, kind: PrincipalKind, roles: &[&str]) -> Principal {
    Principal {
        id: id.into(),
        kind,
        roles: set(roles),
        entitlements: BTreeSet::new(),
        authenticated: true,
        session_id: Some(format!("s-{id}")),
    }
}

fn human(id: &str, roles: &[&str]) -> Principal {
    person(id, PrincipalKind::Human, roles)
}

fn policy_envelope(revision: &str, accept_kinds: &[&str]) -> PolicyEnvelope {
    PolicyEnvelope {
        schema_version: SchemaVersion::default(),
        policy_id: PolicyId::new("pol").unwrap(),
        policy_revision: RevisionId::new(revision).unwrap(),
        administrator_scope: "admins".into(),
        rules: json!({
            "format_version": 1,
            "rules": [
                {"id": "submit", "effect": "allow", "operations": ["submit"],
                 "when": {"op": "present", "attr": "principal.id"}},
                {"id": "accept", "effect": "allow", "operations": ["accept"],
                 "when": {"op": "in", "attr": "principal.kind", "values": accept_kinds}},
                {"id": "admin", "effect": "allow", "operations": ["administer"],
                 "when": {"op": "in", "attr": "principal.roles", "values": ["template-admin"]}},
                {"id": "declass", "effect": "allow", "operations": ["declassify"],
                 "when": {"op": "in", "attr": "principal.roles", "values": ["declassifier"]}},
            ]
        }),
    }
}

fn pol(store: &NamespaceStore, revision: &str, accept_kinds: &[&str], expected: Option<&str>) {
    publish_policy(
        store,
        &policy_envelope(revision, accept_kinds),
        expected,
        "admin",
    )
    .unwrap();
}

fn text_doc(id: &str, rev: &str, text: &str, audiences: &[&str]) -> RevisionDoc {
    RevisionDoc {
        envelope: RevisionEnvelope {
            schema_version: SchemaVersion::default(),
            record_id: RecordId::new(id).unwrap(),
            revision_id: RevisionId::new(rev).unwrap(),
            content_digest: Digest::of(text.as_bytes()),
            payload: PayloadRef::Retained {
                bytes: text.len() as u64,
            },
            authority_class: AuthorityClass {
                class: "canonical".into(),
                permitted_operations: BTreeSet::new(),
            },
            policy_refs: vec![],
            applicability: Applicability::default(),
            disclosure: Disclosure {
                audiences: set(audiences),
                restricted_citations: vec![],
            },
            containment: Containment::default(),
            derivation: Derivation::default(),
            provenance: Provenance::default(),
            commit_position: 0,
        },
        kind: "note".into(),
        text: text.into(),
        relationships: vec![],
        metadata: BTreeMap::new(),
    }
}

fn publish(store: &NamespaceStore, id: &str, rev: &str, text: &str, audiences: &[&str]) {
    let head = store.head(&format!("records/{id}"));
    publish_revision(
        store,
        &text_doc(id, rev, text, audiences),
        Some(head.as_deref()),
        "test",
    )
    .unwrap();
}

/// A store with the policy, the target record and two evidence records.
fn world(name: &str) -> (PathBuf, NamespaceStore) {
    let (dir, store) = open(name);
    pol(&store, "pol1", &["human"], None);
    publish(&store, "doc", "r1", "the original text", &["eng"]);
    publish(&store, "ev1", "e1", "evidence one", &["eng"]);
    publish(&store, "ev2", "e1", "evidence two", &["eng"]);
    (dir, store)
}

fn target(class: TargetClass) -> TargetSpec {
    TargetSpec {
        record: RecordId::new("doc").unwrap(),
        section: None,
        class,
        policy_id: PolicyId::new("pol").unwrap(),
        policy_revision: RevisionId::new("pol1").unwrap(),
        min_independent_origins: 0,
        high_authority: false,
    }
}

fn evidence(kind: &str) -> Vec<EvidenceItem> {
    vec![EvidenceItem {
        record: RecordId::new("ev1").unwrap(),
        revision: RevisionId::new("e1").unwrap(),
        kind: kind.into(),
    }]
}

fn request(id: &str, new_rev: &str, class: TargetClass) -> SubmitRequest {
    SubmitRequest {
        proposal_id: ProposalId::new(id).unwrap(),
        target: target(class),
        expected_bases: BTreeMap::from([("doc".to_string(), Some("r1".to_string()))]),
        new_revision: RevisionId::new(new_rev).unwrap(),
        candidate_text: format!("candidate {id}"),
        candidate_authority: AuthorityClass {
            class: "canonical".into(),
            permitted_operations: BTreeSet::new(),
        },
        applicability: Applicability::default(),
        evidence: evidence("report"),
        cluster: None,
        inputs: vec![],
        output_disclosure: Disclosure::default(),
        declassification: None,
        origin: CandidateOrigin::Human,
        required_approvals: set(&["owner"]),
    }
}

fn any_disclosure() -> impl DisclosureSource {
    |_: &InputRef| Some(Disclosure::default())
}

fn bind(doc: &ProposalDoc, approver: &Principal) -> ApprovalBinding {
    ApprovalBinding {
        approver: approver.clone(),
        proposal_id: doc.envelope.proposal_id.clone(),
        candidate_digest: doc.envelope.candidate_digest.clone(),
        policy_id: doc.target.policy_id.clone(),
        policy_revision: doc.target.policy_revision.clone(),
        approved_at: 100,
    }
}

fn humans_accept<'a>(
    doc: &ProposalDoc,
    approvers: &[&Principal],
    disclosure: &'a dyn DisclosureSource,
) -> AcceptRequest<'a> {
    AcceptRequest {
        proposal_id: doc.envelope.proposal_id.clone(),
        expected_revision: doc.revision_name(),
        acceptance: Acceptance::Humans {
            bindings: approvers.iter().map(|a| bind(doc, a)).collect(),
            authenticated: approvers.iter().map(|a| (*a).clone()).collect(),
        },
        disclosure,
        evaluation: None,
        now: 100,
    }
}

fn auto_request<'a>(
    p: &ProposalDoc,
    who: &Principal,
    d: &'a dyn DisclosureSource,
    ev: Option<EvaluationEvidence<'a>>,
) -> AcceptRequest<'a> {
    AcceptRequest {
        proposal_id: p.envelope.proposal_id.clone(),
        expected_revision: p.revision_name(),
        acceptance: Acceptance::Automatic {
            service: who.clone(),
        },
        disclosure: d,
        evaluation: ev,
        now: 100,
    }
}

fn attempt<'a>(
    p: &ProposalDoc,
    who: &Principal,
    d: &'a dyn DisclosureSource,
    ev: Option<EvaluationEvidence<'a>>,
) -> AcceptRequest<'a> {
    let mut r = auto_request(p, who, d, ev);
    r.expected_revision = "r1".into();
    r
}

fn submit_ok(store: &NamespaceStore, who: &Principal, r: SubmitRequest) -> ProposalDoc {
    submit(store, who, r, &any_disclosure(), 10).unwrap()
}

fn pid(s: &str) -> ProposalId {
    ProposalId::new(s).unwrap()
}

// --- dispositions ----------------------------------------------------------------

#[test]
fn accept_publishes_the_candidate_atomically_and_records_exact_approvals() {
    let (_d, store) = world("accept");
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);
    let doc = submit_ok(&store, &agent, request("p1", "r2", TargetClass::Ordinary));
    assert_eq!(doc.status(), ProposalStatus::Pending);
    assert!(doc.envelope.approvals.is_empty());
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));

    let d = any_disclosure();
    let done = accept(&store, humans_accept(&doc, &[&alice], &d)).unwrap();
    assert_eq!(done.status(), ProposalStatus::Accepted);
    assert_eq!(done.envelope.approvals, set(&["alice"]));
    assert_eq!(store.head("records/doc").as_deref(), Some("r2"));
    assert_eq!(store.head("proposals/p1").as_deref(), Some("r2"));
    let loaded = load_proposal(&store, &pid("p1")).unwrap();
    assert_eq!(
        loaded.published_revision,
        Some(RevisionId::new("r2").unwrap())
    );
    // The published revision cites its evidence, descends from its base and
    // keeps the generator's name in its derivation.
    let path = ObjectPath::revision("records", "doc", "r2").unwrap();
    let published: RevisionDoc =
        serde_json::from_slice(&store.read_object(&path).unwrap().unwrap()).unwrap();
    assert_eq!(published.text, "candidate p1");
    assert_eq!(
        published.envelope.derivation.parents,
        vec![RevisionId::new("r1").unwrap()]
    );
    assert_eq!(published.envelope.derivation.cites.len(), 1);
}

#[test]
fn reject_withdraw_and_supersede_are_terminal_and_guarded() {
    let (_d, store) = world("dispositions");
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);

    // reject: independent actor with accept permission; the submitter cannot.
    let p1 = submit_ok(&store, &agent, request("p1", "r2", TargetClass::Ordinary));
    assert!(matches!(
        reject(&store, &agent, &pid("p1"), "r1", "mine", 20),
        Err(ProposalError::SelfApproval(_))
    ));
    let bot = person("bot", PrincipalKind::Agent, &[]);
    assert!(matches!(
        reject(&store, &bot, &pid("p1"), "r1", "no", 20),
        Err(ProposalError::NotPermitted { .. })
    ));
    assert!(matches!(
        reject(&store, &alice, &pid("p1"), "r9", "stale", 20),
        Err(ProposalError::StaleProposal { .. })
    ));
    let rejected = reject(&store, &alice, &pid("p1"), "r1", "wrong", 20).unwrap();
    assert_eq!(rejected.status(), ProposalStatus::Rejected);
    assert_eq!(rejected.envelope.reason.as_deref(), Some("wrong"));
    assert_eq!(rejected.envelope.actor.as_deref(), Some("alice"));
    // terminal
    let d = any_disclosure();
    assert!(matches!(
        accept(&store, humans_accept(&p1, &[&alice], &d)),
        Err(ProposalError::StaleProposal { .. })
    ));
    let mut again = humans_accept(&p1, &[&alice], &d);
    again.expected_revision = "r2".into();
    assert_eq!(
        accept(&store, again).unwrap_err(),
        ProposalError::NotPending(ProposalStatus::Rejected)
    );
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));

    // withdraw: the submitter, or an administrator; nobody else.
    submit_ok(&store, &agent, request("p2", "r3", TargetClass::Ordinary));
    assert!(matches!(
        withdraw(&store, &alice, &pid("p2"), "r1", "x", 30),
        Err(ProposalError::NotPermitted { .. })
    ));
    let w = withdraw(&store, &agent, &pid("p2"), "r1", "changed my mind", 30).unwrap();
    assert_eq!(w.status(), ProposalStatus::Withdrawn);
    submit_ok(&store, &agent, request("p2b", "r3b", TargetClass::Ordinary));
    let admin = human("root", &["template-admin"]);
    assert_eq!(
        withdraw(&store, &admin, &pid("p2b"), "r1", "admin", 31)
            .unwrap()
            .status(),
        ProposalStatus::Withdrawn
    );

    // supersede: same target, both pending, one commit.
    submit_ok(&store, &agent, request("old", "r4", TargetClass::Ordinary));
    submit_ok(&store, &agent, request("new", "r5", TargetClass::Ordinary));
    assert!(matches!(
        supersede(
            &store,
            &alice,
            &Supersession {
                id: &pid("old"),
                expected_revision: "r1",
                successor: &pid("new"),
                expected_successor_revision: "r1",
                reason: "x"
            },
            40
        ),
        Err(ProposalError::NotPermitted { .. })
    ));
    let s = supersede(
        &store,
        &agent,
        &Supersession {
            id: &pid("old"),
            expected_revision: "r1",
            successor: &pid("new"),
            expected_successor_revision: "r1",
            reason: "better",
        },
        40,
    )
    .unwrap();
    assert_eq!(s.status(), ProposalStatus::Superseded);
    assert_eq!(s.superseded_by, Some(pid("new")));
    let successor = load_proposal(&store, &pid("new")).unwrap();
    assert_eq!(successor.status(), ProposalStatus::Pending);
    assert_eq!(successor.sequence, 2);
    assert!(successor
        .history
        .last()
        .unwrap()
        .reason
        .as_deref()
        .unwrap()
        .contains("old"));
    // the superseded one is terminal, and nothing supersedes itself
    assert!(matches!(
        withdraw(&store, &agent, &pid("old"), "r2", "x", 41),
        Err(ProposalError::NotPending(ProposalStatus::Superseded))
    ));
    assert!(matches!(
        supersede(
            &store,
            &agent,
            &Supersession {
                id: &pid("new"),
                expected_revision: "r2",
                successor: &pid("new"),
                expected_successor_revision: "r2",
                reason: "x"
            },
            42
        ),
        Err(ProposalError::Invalid(_))
    ));
}

// --- races -----------------------------------------------------------------------

#[test]
fn acceptance_races_with_base_policy_and_permission_changes() {
    let (_d, store) = world("races");
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);

    // A base that moved after submission: refused, nothing published.
    let p = submit_ok(
        &store,
        &agent,
        request("p-base", "r2", TargetClass::Ordinary),
    );
    publish(&store, "doc", "r1b", "someone else's edit", &["eng"]);
    let d = any_disclosure();
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &d)),
        Err(ProposalError::StaleBase { .. })
    ));
    assert_eq!(store.head("proposals/p-base").as_deref(), Some("r1"));
    assert_eq!(store.head("records/doc").as_deref(), Some("r1b"));

    // A base that moves *during* the acceptance, after every check and before
    // the commit: the commit's own head precondition refuses it.
    let mut r = request("p-race", "r3", TargetClass::Ordinary);
    r.expected_bases = BTreeMap::from([("doc".to_string(), Some("r1b".to_string()))]);
    r.inputs = vec![InputRef {
        record: RecordId::new("ev1").unwrap(),
        revision: RevisionId::new("e1").unwrap(),
    }];
    r.output_disclosure = Disclosure {
        audiences: set(&["eng"]),
        restricted_citations: vec![],
    };
    let p = submit(&store, &agent, r, &StoreDisclosure(&store), 10).unwrap();
    let moved = Cell::new(false);
    let racing = |i: &InputRef| {
        if !moved.replace(true) {
            publish(&store, "doc", "r1c", "raced edit", &["eng"]);
        }
        StoreDisclosure(&store).disclosure(i)
    };
    let err = accept(&store, humans_accept(&p, &[&alice], &racing)).unwrap_err();
    assert!(matches!(err, ProposalError::Conflict(_)), "{err:?}");
    assert_eq!(store.head("proposals/p-race").as_deref(), Some("r1"));
    assert_eq!(store.head("records/doc").as_deref(), Some("r1c"));

    // A policy revision published after submission: the proposal is bound to
    // the old revision and acceptance is refused.
    let mut r = request("p-policy", "r4", TargetClass::Ordinary);
    r.expected_bases = BTreeMap::from([("doc".to_string(), Some("r1c".to_string()))]);
    let p = submit_ok(&store, &agent, r);
    pol(&store, "pol2", &["human"], Some("pol1"));
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &d)),
        Err(ProposalError::PolicyChanged { .. })
    ));

    // A new submission binds to pol2; permission is then removed (pol3 allows
    // only services to accept). Humans bound to pol2 cannot accept under pol3.
    let mut r = request("p-perm", "r5", TargetClass::Ordinary);
    r.expected_bases = BTreeMap::from([("doc".to_string(), Some("r1c".to_string()))]);
    r.target.policy_revision = RevisionId::new("pol2").unwrap();
    let p = submit_ok(&store, &agent, r);
    pol(&store, "pol3", &["service"], Some("pol2"));
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &d)),
        Err(ProposalError::PolicyChanged { .. })
    ));
    // Submitting against the superseded revision is refused as well.
    let mut r = request("p-old", "r6", TargetClass::Ordinary);
    r.expected_bases = BTreeMap::from([("doc".to_string(), Some("r1c".to_string()))]);
    assert!(matches!(
        submit(&store, &agent, r, &d, 10),
        Err(ProposalError::PolicyChanged { .. })
    ));
}

#[test]
fn policy_changing_during_the_acceptance_commit_is_a_conflict() {
    let (_d, store) = world("policy-race");
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);
    let mut r = request("p1", "r2", TargetClass::Ordinary);
    r.inputs = vec![InputRef {
        record: RecordId::new("ev1").unwrap(),
        revision: RevisionId::new("e1").unwrap(),
    }];
    r.output_disclosure = Disclosure {
        audiences: set(&["eng"]),
        restricted_citations: vec![],
    };
    let p = submit(&store, &agent, r, &StoreDisclosure(&store), 10).unwrap();
    // The disclosure source runs after the policy was loaded and before the
    // commit: it publishes a new policy revision in that window.
    let fired = Cell::new(false);
    let source = |i: &InputRef| {
        if !fired.replace(true) {
            pol(&store, "pol2", &["human"], Some("pol1"));
        }
        StoreDisclosure(&store).disclosure(i)
    };
    let err = accept(&store, humans_accept(&p, &[&alice], &source)).unwrap_err();
    assert!(matches!(err, ProposalError::Conflict(_)), "{err:?}");
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));
    assert_eq!(store.head("proposals/p1").as_deref(), Some("r1"));
}

// --- approvals --------------------------------------------------------------------

#[test]
fn approvals_are_exact_independent_and_bound() {
    let (_d, store) = world("approvals");
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);
    let bob = human("bob", &["security"]);
    let carol = human("carol", &["owner", "security"]);
    let d = any_disclosure();
    let mut r = request("p1", "r2", TargetClass::Ordinary);
    r.required_approvals = set(&["owner", "security"]);
    let p = submit_ok(&store, &agent, r);

    // too few, too many
    assert_eq!(
        accept(&store, humans_accept(&p, &[&alice], &d)).unwrap_err(),
        ProposalError::ApprovalsRequired {
            required: 2,
            supplied: 1
        }
    );
    let dave = human("dave", &["owner"]);
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice, &bob, &dave], &d)),
        Err(ProposalError::ApprovalsRequired { .. })
    ));
    // one person twice
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&carol, &carol], &d)),
        Err(ProposalError::DuplicateApprover(_))
    ));
    // two owners, no security
    assert_eq!(
        accept(&store, humans_accept(&p, &[&alice, &dave], &d)).unwrap_err(),
        ProposalError::ApprovalRolesUnmatched
    );
    // the submitter and the generating executor
    let me = human("gen-1", &["owner"]);
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&me, &bob], &d)),
        Err(ProposalError::SelfApproval(_))
    ));
    // a machine approver is not an approver
    let robot = person("robot", PrincipalKind::Agent, &["owner"]);
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&robot, &bob], &d)),
        Err(ProposalError::Authority(_))
    ));
    // an approval not bound to this candidate, or by a person the service did
    // not authenticate for this request
    let mut req = humans_accept(&p, &[&alice, &bob], &d);
    if let Acceptance::Humans { bindings, .. } = &mut req.acceptance {
        bindings[0].candidate_digest = Digest::of(b"another candidate");
    }
    assert!(matches!(
        accept(&store, req),
        Err(ProposalError::Authority(_))
    ));
    let mut req = humans_accept(&p, &[&alice, &bob], &d);
    if let Acceptance::Humans { authenticated, .. } = &mut req.acceptance {
        authenticated.pop();
    }
    assert!(matches!(
        accept(&store, req),
        Err(ProposalError::Authority(_))
    ));
    // nothing above moved anything
    assert_eq!(store.head("proposals/p1").as_deref(), Some("r1"));
    // exactly the right two
    let done = accept(&store, humans_accept(&p, &[&alice, &bob], &d)).unwrap();
    assert_eq!(done.envelope.approvals, set(&["alice", "bob"]));
}

#[test]
fn executor_self_approval_cannot_accept_fixed_foundation_or_declassifying_targets() {
    let (_d, store) = world("fixed");
    let exec = person(
        "exec-1",
        PrincipalKind::Service,
        &["template-admin", "declassifier", "owner"],
    );
    let alice = human("alice", &["owner"]);
    let admin = human("root", &["owner", "template-admin"]);
    let d = any_disclosure();

    for (class, label) in [
        (TargetClass::FixedSection, "fixed"),
        (TargetClass::HumanFoundation, "foundation"),
    ] {
        let mut r = request(label, &format!("{label}-r"), class);
        r.origin = CandidateOrigin::Generated {
            executor: "exec-1".into(),
            attested_inputs: true,
        };
        let p = submit_ok(&store, &exec, r);
        // automatic acceptance is refused outright
        let mut req = humans_accept(&p, &[], &d);
        req.acceptance = Acceptance::Automatic {
            service: person("rule-engine", PrincipalKind::Service, &[]),
        };
        assert!(matches!(
            accept(&store, req),
            Err(ProposalError::HumanTransitionRequired(_))
        ));
        // the executor approving its own candidate, even holding every role
        assert!(matches!(
            accept(&store, humans_accept(&p, &[&exec], &d)),
            Err(ProposalError::SelfApproval(_))
        ));
    }
    // A fixed section also needs administration, not just acceptance.
    let p = load_proposal(&store, &pid("fixed")).unwrap();
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &d)),
        Err(ProposalError::ApproverNeedsAdministration(_))
    ));
    let done = accept(&store, humans_accept(&p, &[&admin], &d)).unwrap();
    assert_eq!(done.status(), ProposalStatus::Accepted);

    // Declassification: a grant by the executor itself is refused at submit; a
    // grant from an independent declassifier works, and an approver must also
    // hold the declassify permission.
    let widen = |id: &str, rev: &str, grant_by: Principal| {
        let mut r = request(id, rev, TargetClass::Declassification);
        r.expected_bases = BTreeMap::from([("doc".to_string(), store.head("records/doc"))]);
        r.inputs = vec![InputRef {
            record: RecordId::new("ev1").unwrap(),
            revision: RevisionId::new("e1").unwrap(),
        }];
        r.output_disclosure = Disclosure {
            audiences: set(&["eng", "public"]),
            restricted_citations: vec![],
        };
        r.origin = CandidateOrigin::Generated {
            executor: "exec-1".into(),
            attested_inputs: true,
        };
        r.declassification = Some(DeclassificationGrant {
            by: grant_by,
            policy_id: PolicyId::new("pol").unwrap(),
            policy_revision: RevisionId::new("pol1").unwrap(),
            added_audiences: set(&["public"]),
        });
        r
    };
    let store_src = StoreDisclosure(&store);
    assert!(matches!(
        submit(
            &store,
            &exec,
            widen("d0", "dr0", exec.clone()),
            &store_src,
            10
        ),
        Err(ProposalError::SelfApproval(_))
    ));
    let declassifier = human("dora", &["declassifier"]);
    let p = submit(
        &store,
        &exec,
        widen("d1", "dr1", declassifier.clone()),
        &store_src,
        10,
    )
    .unwrap();
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &store_src)),
        Err(ProposalError::ApproverNeedsDeclassification(_))
    ));
    let dora_owner = human("dora2", &["owner", "declassifier"]);
    let done = accept(&store, humans_accept(&p, &[&dora_owner], &store_src)).unwrap();
    assert_eq!(done.status(), ProposalStatus::Accepted);
    // No grant at all on a declassification target is refused.
    let mut r = widen("d2", "dr2", declassifier);
    r.declassification = None;
    assert_eq!(
        submit(&store, &exec, r, &store_src, 10).unwrap_err(),
        ProposalError::DeclassificationRequired
    );
}

#[test]
fn cross_audience_synthesis_cannot_widen_and_inputs_are_rechecked_on_commit() {
    let (_d, store) = world("disclosure");
    publish(&store, "sales", "s1", "sales data", &["sales"]);
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);
    let inputs = vec![
        InputRef {
            record: RecordId::new("ev1").unwrap(),
            revision: RevisionId::new("e1").unwrap(),
        },
        InputRef {
            record: RecordId::new("sales").unwrap(),
            revision: RevisionId::new("s1").unwrap(),
        },
    ];
    let src = StoreDisclosure(&store);

    // eng + sales inputs have no common audience: a result for either, or for
    // both, is a widening. A citation list does not change that.
    for audiences in [&["eng"][..], &["sales"], &["eng", "sales"]] {
        let mut r = request("syn", "r2", TargetClass::Ordinary);
        r.inputs = inputs.clone();
        r.output_disclosure = Disclosure {
            audiences: set(audiences),
            restricted_citations: vec![],
        };
        r.evidence = evidence("report");
        assert!(
            matches!(
                submit(&store, &agent, r, &src, 10),
                Err(ProposalError::Authority(_))
            ),
            "{audiences:?}"
        );
    }
    // Nobody-visible output is allowed.
    let mut r = request("syn", "r2", TargetClass::Ordinary);
    r.inputs = inputs.clone();
    submit(&store, &agent, r, &src, 10).unwrap();

    // Inputs that narrow between submission and commit are re-read on commit.
    let mut r = request("narrow", "r3", TargetClass::Ordinary);
    r.inputs = vec![inputs[0].clone()];
    r.output_disclosure = Disclosure {
        audiences: set(&["eng"]),
        restricted_citations: vec![],
    };
    r.expected_bases = BTreeMap::from([("doc".to_string(), Some("r1".to_string()))]);
    let p = submit(&store, &agent, r, &src, 10).unwrap();
    let narrowed = |_: &InputRef| {
        Some(Disclosure {
            audiences: set(&["legal"]),
            restricted_citations: vec![],
        })
    };
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &narrowed)),
        Err(ProposalError::Authority(_))
    ));
    // An input that was purged or withdrawn is unavailable, not permissive.
    let gone = |_: &InputRef| None;
    assert!(matches!(
        accept(&store, humans_accept(&p, &[&alice], &gone)),
        Err(ProposalError::InputUnavailable(_))
    ));
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));
    assert!(accept(&store, humans_accept(&p, &[&alice], &src)).is_ok());
}

// --- evidence --------------------------------------------------------------------

fn report(id: &str, origin: ReportOrigin) -> Report {
    Report {
        id: id.into(),
        reporter: format!("u-{id}"),
        origin,
    }
}

#[test]
fn copied_reports_never_become_independent_confirmations() {
    let mut c = EvidenceCluster::new();
    c.add(report(
        "r0",
        ReportOrigin::Original {
            event: "evt-1".into(),
        },
    ))
    .unwrap();
    for i in 1..20 {
        c.add(report(
            &format!("r{i}"),
            ReportOrigin::Copy { of: "r0".into() },
        ))
        .unwrap();
    }
    // The same report again is a no-op; conflicting content is refused.
    assert!(!c
        .add(report("r1", ReportOrigin::Copy { of: "r0".into() }))
        .unwrap());
    assert!(c.add(report("r1", ReportOrigin::Unknown)).is_err());
    let s = c.summarize();
    assert_eq!(s.independent_confirmations(), 1);
    assert_eq!(s.derivative_copies["evt-1"], 19);
    assert!(!c.confirms(2));

    // Chains of copies, consumed deliveries, re-imports and unknown ancestry
    // add nothing; a copy of an unknown report is unknown.
    c.add(report("c1", ReportOrigin::Copy { of: "r5".into() }))
        .unwrap();
    c.add(report(
        "d1",
        ReportOrigin::ConsumedDelivery {
            delivery: "dl-1".into(),
        },
    ))
    .unwrap();
    c.add(report(
        "s1",
        ReportOrigin::SyntheticReimport { of: "r0".into() },
    ))
    .unwrap();
    c.add(report("u1", ReportOrigin::Unknown)).unwrap();
    c.add(report("cu", ReportOrigin::Copy { of: "u1".into() }))
        .unwrap();
    c.add(report(
        "cm",
        ReportOrigin::Copy {
            of: "nothing".into(),
        },
    ))
    .unwrap();
    let s = c.summarize();
    assert_eq!(s.independent_confirmations(), 1);
    assert_eq!(s.derivative_copies["evt-1"], 20);
    assert_eq!(s.consumed_deliveries, set(&["dl-1"]));
    assert_eq!(s.synthetic_reimports, 1);
    assert_eq!(s.unknown_ancestry, set(&["u1", "cu", "cm"]));
    // A second first-hand event is what makes two.
    c.add(report(
        "r-other",
        ReportOrigin::Original {
            event: "evt-2".into(),
        },
    ))
    .unwrap();
    assert!(c.confirms(2));
    // A copy cycle cannot loop and is unknown.
    let mut cyc = EvidenceCluster::new();
    cyc.add(report("a", ReportOrigin::Copy { of: "b".into() }))
        .unwrap();
    cyc.add(report("b", ReportOrigin::Copy { of: "a".into() }))
        .unwrap();
    assert_eq!(cyc.summarize().unknown_ancestry.len(), 2);
}

#[test]
fn a_target_that_needs_independent_origins_is_not_satisfied_by_copies() {
    let (_d, store) = world("amplify");
    let agent = person("gen-1", PrincipalKind::Agent, &[]);
    let alice = human("alice", &["owner"]);
    let d = any_disclosure();
    let mut cluster = EvidenceCluster::new();
    cluster
        .add(report(
            "r0",
            ReportOrigin::Original {
                event: "evt-1".into(),
            },
        ))
        .unwrap();
    for i in 1..20 {
        cluster
            .add(report(
                &format!("r{i}"),
                ReportOrigin::Copy { of: "r0".into() },
            ))
            .unwrap();
    }
    let mut r = request("p1", "r2", TargetClass::Ordinary);
    r.target.min_independent_origins = 2;
    r.cluster = Some(cluster.clone());
    let p = submit_ok(&store, &agent, r);
    assert_eq!(
        accept(&store, humans_accept(&p, &[&alice], &d)).unwrap_err(),
        ProposalError::InsufficientIndependentEvidence {
            required: 2,
            found: 1
        }
    );
    // A genuinely independent second event is enough for a new proposal.
    cluster
        .add(report(
            "r-b",
            ReportOrigin::Original {
                event: "evt-2".into(),
            },
        ))
        .unwrap();
    let mut r = request("p2", "r2", TargetClass::Ordinary);
    r.target.min_independent_origins = 2;
    r.cluster = Some(cluster);
    let p = submit_ok(&store, &agent, r);
    assert!(accept(&store, humans_accept(&p, &[&alice], &d)).is_ok());
}

// --- forged imports and automatic acceptance ----------------------------------------

#[test]
fn imported_status_and_approvals_are_provenance_only() {
    let (_d, store) = world("import");
    let importer = person("importer", PrincipalKind::Service, &[]);
    let d = any_disclosure();
    let mut r = request(
        "p1",
        "r2",
        TargetClass::Delegated {
            evidence_kinds: set(&["report"]),
        },
    );
    r.origin = CandidateOrigin::Generated {
        executor: "someone".into(),
        attested_inputs: true,
    };
    let imported = import_proposal(
        &store,
        &importer,
        r,
        ImportedClaims {
            status: ProposalStatus::Accepted,
            approvals: set(&["alice", "bob"]),
        },
        &d,
        10,
    )
    .unwrap();
    // The claim of acceptance is recorded and nothing more.
    assert_eq!(imported.status(), ProposalStatus::Pending);
    assert!(imported.envelope.approvals.is_empty());
    assert_eq!(imported.origin, CandidateOrigin::External);
    assert_eq!(
        imported.imported.as_ref().unwrap().approvals,
        set(&["alice", "bob"])
    );
    assert_eq!(store.head("records/doc").as_deref(), Some("r1"));

    // An imported identity is never an authenticated approver.
    let ghost = Principal::imported("alice", PrincipalKind::Human);
    let mut req = humans_accept(&imported, &[&ghost], &d);
    req.expected_revision = "r1".into();
    assert!(matches!(
        accept(&store, req),
        Err(ProposalError::ApprovalsRequired { .. }) | Err(ProposalError::Authority(_))
    ));
    let alice = human("alice", &["owner"]);
    let mut req = humans_accept(&imported, &[&ghost], &d);
    if let Acceptance::Humans { authenticated, .. } = &mut req.acceptance {
        authenticated.push(alice);
    }
    assert!(matches!(
        accept(&store, req),
        Err(ProposalError::Authority(_))
    ));
    // The bare names count for nothing; zero bindings is zero approvals, and a
    // human route needs at least one.
    assert_eq!(
        accept(&store, humans_accept(&imported, &[], &d)).unwrap_err(),
        ProposalError::ApprovalsRequired {
            required: 1,
            supplied: 0
        }
    );
    // And an external submission cannot ride a delegation: its inputs were
    // never attested.
    let mut req = humans_accept(&imported, &[], &d);
    req.acceptance = Acceptance::Automatic {
        service: person("rule-engine", PrincipalKind::Service, &[]),
    };
    assert_eq!(
        accept(&store, req).unwrap_err(),
        ProposalError::UnattestedInputs
    );
}

#[test]
fn automatic_acceptance_is_delegated_attested_and_evaluated() {
    let (_d, store) = world("auto");
    let exec = person("exec-1", PrincipalKind::Agent, &[]);
    let rules = person("rule-engine", PrincipalKind::Service, &[]);
    let d = any_disclosure();
    pol(&store, "pol2", &["human", "service"], Some("pol1"));
    let delegated = |id: &str, kinds: &[&str], high: bool, attested: bool| {
        let mut r = request(
            id,
            "r2",
            TargetClass::Delegated {
                evidence_kinds: set(kinds),
            },
        );
        r.target.policy_revision = RevisionId::new("pol2").unwrap();
        r.target.high_authority = high;
        r.origin = CandidateOrigin::Generated {
            executor: "exec-1".into(),
            attested_inputs: attested,
        };
        r.required_approvals = BTreeSet::new();
        r
    };
    let auto = |p: &ProposalDoc, who: &Principal, _: Option<()>| auto_request(p, who, &d, None);

    // evidence kind outside the delegation
    let p = submit_ok(&store, &exec, delegated("a1", &["metric"], false, true));
    assert!(matches!(
        accept(&store, auto(&p, &rules, None)),
        Err(ProposalError::AutomaticNotDelegated(_))
    ));
    // unattested inputs
    let p = submit_ok(&store, &exec, delegated("a2", &["report"], false, false));
    assert_eq!(
        accept(&store, auto(&p, &rules, None)).unwrap_err(),
        ProposalError::UnattestedInputs
    );
    // the executor cannot be the rule that accepts
    let p = submit_ok(&store, &exec, delegated("a3", &["report"], false, true));
    let exec_service = person("exec-1", PrincipalKind::Service, &[]);
    assert!(matches!(
        accept(&store, auto(&p, &exec_service, None)),
        Err(ProposalError::SelfApproval(_))
    ));
    // a human is not the automatic route
    assert!(matches!(
        accept(&store, auto(&p, &human("alice", &[]), None)),
        Err(ProposalError::SelfApproval(_))
    ));
    // accepted: delegated, attested, ordinary authority
    let done = accept(&store, auto(&p, &rules, None)).unwrap();
    assert_eq!(done.status(), ProposalStatus::Accepted);
    assert_eq!(done.envelope.approvals, set(&["rule-engine"]));
    let path = ObjectPath::revision("records", "doc", "r2").unwrap();
    let published: RevisionDoc =
        serde_json::from_slice(&store.read_object(&path).unwrap().unwrap()).unwrap();
    // synthetic origin survives promotion
    assert!(published
        .envelope
        .derivation
        .transformation
        .unwrap()
        .contains("generated-by:exec-1"));
}

// --- feedback lineage ----------------------------------------------------------------

fn delivery(store: &NamespaceStore, id: &str, audiences: &[&str]) {
    let env = DeliveryEnvelope {
        schema_version: SchemaVersion::default(),
        delivery_id: DeliveryId::new(id).unwrap(),
        channel_id: ChannelId::new("ch").unwrap(),
        channel_revision: RevisionId::new("c1").unwrap(),
        projection_revision: RevisionId::new("pr1").unwrap(),
        variant: DeliveryVariant::default(),
        snapshot_position: 1,
        content_digest: Digest::of(b"rendered"),
        manifest_digest: None,
        disclosure: Disclosure {
            audiences: set(audiences),
            restricted_citations: vec![],
        },
    };
    let bytes = serde_json::to_vec(&env).unwrap();
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision("deliveries", id, "d1").unwrap(),
            &bytes,
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: sha256_hex(&bytes),
                ..CommitRequest::default()
            },
        )
        .unwrap();
}

fn caller(audiences: &[&str]) -> Caller {
    Caller {
        principal: "c".into(),
        audiences: set(audiences),
    }
}

fn confounders(model: &str) -> Confounders {
    Confounders {
        model: Some(model.into()),
        tools: BTreeMap::from([("linter".to_string(), "1.0".to_string())]),
        sources: BTreeMap::from([("kb".to_string(), "s7".to_string())]),
        environment: Some("prod".into()),
    }
}

struct Lineage {
    consumption: String,
    outcome: String,
    diagnosis: String,
}

fn failed_task(store: &NamespaceStore, consumer: &Principal, confounder_model: &str) -> Lineage {
    delivery(store, "dl-1", &["eng"]);
    let consumption = record_consumption(store, &caller(&["eng"]), consumer, "dl-1", 1).unwrap();
    record_declared_use(store, consumer, &consumption.id, "used the build advice", 2).unwrap();
    let action = record_action(store, consumer, &consumption.id, "ci-run-991", 3).unwrap();
    let outcome = record_outcome(
        store,
        consumer,
        OutcomeReport {
            action: action.id,
            result: OutcomeResult::Failure,
            evidence: Some(Digest::of(b"ci log")),
            attribution: Attribution::Weak,
            confounders: confounders(confounder_model),
        },
        4,
    )
    .unwrap();
    let diag = record_diagnosis(
        store,
        &person("gen-1", PrincipalKind::Agent, &[]),
        &outcome.id,
        "the advice names a removed flag",
        Some(97),
        Attribution::Weak,
        5,
    )
    .unwrap();
    Lineage {
        consumption: consumption.id,
        outcome: outcome.id,
        diagnosis: diag.id,
    }
}

fn plan(role: &str) -> EvaluationPlan {
    EvaluationPlan {
        metric: "ci pass rate".into(),
        held_out_workload: "week-42 tasks".into(),
        horizon_secs: 7 * 86_400,
        baseline_confounders: confounders("m1"),
        evaluator_role: role.into(),
    }
}

fn intervention_request(id: &str, diagnosis: &str) -> InterventionRequest {
    InterventionRequest {
        id: id.into(),
        diagnosis: diagnosis.into(),
        hypothesis: "remove the stale flag from the build advice".into(),
        baseline: vec![BaselineRef {
            record: "doc".into(),
            revision: "r1".into(),
        }],
        affected_consumers: set(&["agent-fleet", "ci-bot"]),
        plan: plan("evaluator"),
        withdrawal: WithdrawalPolicy {
            on_inconclusive: false,
            notify_consumers: true,
        },
        proposal: None,
    }
}

fn evaluation(
    id: &str,
    verdict: Verdict,
    evidence: bool,
    attribution: Attribution,
    model: &str,
    confidence: Option<u8>,
) -> EvaluationReport {
    EvaluationReport {
        intervention: id.into(),
        verdict,
        evidence: evidence.then(|| Digest::of(b"held-out results")),
        attribution,
        confounders: confounders(model),
        held_out: true,
        model_confidence: confidence,
    }
}

#[test]
fn a_failed_task_traces_through_intervention_to_independent_withdrawal() {
    let (_d, store) = world("lineage");
    let consumer = person("agent-fleet", PrincipalKind::Agent, &[]);
    let l = failed_task(&store, &consumer, "m1");

    // Six distinct records, each pointing at the last.
    let chain = lineage(&store, &l.diagnosis).unwrap();
    let kinds: Vec<_> = chain.iter().map(|r| r.body.kind()).collect();
    assert_eq!(kinds, ["diagnosis", "outcome", "action", "consumption"]);
    assert_eq!(chain[1].id, l.outcome);
    assert_eq!(chain[3].id, l.consumption);
    // Declared use is its own record off the same consumption.
    let used = lineage(&store, &chain[3].id).unwrap();
    assert_eq!(used.len(), 1);

    // An intervention must bind everything.
    let gen = person("gen-1", PrincipalKind::Agent, &[]);
    for (mutate, why) in [
        (
            (|r: &mut InterventionRequest| r.hypothesis = " ".into())
                as fn(&mut InterventionRequest),
            "hypothesis",
        ),
        (|r| r.baseline.clear(), "baseline"),
        (|r| r.affected_consumers.clear(), "consumers"),
        (|r| r.plan.metric.clear(), "plan"),
        (|r| r.plan.evaluator_role.clear(), "plan"),
    ] {
        let mut r = intervention_request("iv-1", &l.diagnosis);
        mutate(&mut r);
        assert!(
            matches!(
                open_intervention(&store, &gen, r),
                Err(FeedbackError::Incomplete(_))
            ),
            "{why}"
        );
    }
    let mut r = intervention_request("iv-1", &l.diagnosis);
    r.baseline[0].revision = "nope".into();
    assert!(matches!(
        open_intervention(&store, &gen, r),
        Err(FeedbackError::Missing(_))
    ));
    let iv = open_intervention(&store, &gen, intervention_request("iv-1", &l.diagnosis)).unwrap();
    assert_eq!(iv.status, InterventionStatus::Candidate);
    assert!(!iv.baseline_restored);

    // The generator and the diagnosis author cannot evaluate; nor can someone
    // without the evaluator role.
    let ev_role = person("eval-1", PrincipalKind::Human, &["evaluator"]);
    assert!(matches!(
        record_evaluation(
            &store,
            &person("gen-1", PrincipalKind::Agent, &["evaluator"]),
            evaluation(
                "iv-1",
                Verdict::Pass,
                true,
                Attribution::Supported,
                "m1",
                None
            ),
            6
        ),
        Err(FeedbackError::NotIndependent(_))
    ));
    assert!(matches!(
        record_evaluation(
            &store,
            &person("eval-0", PrincipalKind::Human, &[]),
            evaluation(
                "iv-1",
                Verdict::Pass,
                true,
                Attribution::Supported,
                "m1",
                None
            ),
            6
        ),
        Err(FeedbackError::NotEvaluator { .. })
    ));
    // No failing evaluation yet: no withdrawal.
    assert_eq!(
        fail_intervention(&store, &gen, "iv-1", "i1", &[], Disposition::Withdraw, 7).unwrap_err(),
        FeedbackError::NoFailingEvaluation
    );
    let failed = record_evaluation(
        &store,
        &ev_role,
        evaluation(
            "iv-1",
            Verdict::Fail,
            true,
            Attribution::Supported,
            "m1",
            None,
        ),
        8,
    )
    .unwrap();
    let eval = load_feedback(&store, &failed.id).unwrap();
    // The chain of an evaluation reaches the original delivery.
    assert_eq!(
        lineage(&store, &failed.id).unwrap().last().unwrap().id,
        l.consumption
    );
    assert_eq!(
        promotion_gate(&iv, std::slice::from_ref(&eval), AuthorityLevel::Low).unwrap_err(),
        PromotionRefusal::Failed
    );
    let out = fail_intervention(
        &store,
        &ev_role,
        "iv-1",
        "i1",
        std::slice::from_ref(&eval),
        Disposition::Withdraw,
        9,
    )
    .unwrap();
    assert!(matches!(out.status, InterventionStatus::Withdrawn { .. }));
    assert_eq!(out.invalidated_consumers, set(&["agent-fleet", "ci-bot"]));
    assert!(!out.baseline_restored);
    assert_eq!(store.head("interventions/iv-1").as_deref(), Some("i2"));
    // terminal; stale revisions refused
    assert!(matches!(
        fail_intervention(
            &store,
            &gen,
            "iv-1",
            "i2",
            std::slice::from_ref(&eval),
            Disposition::Withdraw,
            10
        ),
        Err(FeedbackError::NotACandidate(_))
    ));
    assert!(matches!(
        fail_intervention(
            &store,
            &gen,
            "iv-1",
            "i1",
            &[eval],
            Disposition::Withdraw,
            10
        ),
        Err(FeedbackError::StaleIntervention { .. })
    ));

    // Rolling back never restores a revoked baseline.
    let revoked = set(&["r1"]);
    let plan = rollback_plan(&out, &revoked);
    assert!(plan.may_return.is_empty());
    assert_eq!(plan.refused.len(), 1);
    assert!(plan.requires_new_proposal);
    let plan = rollback_plan(&out, &BTreeSet::new());
    assert_eq!(plan.may_return.len(), 1);
    assert!(plan.requires_new_proposal);
}

#[test]
fn a_failed_intervention_can_be_superseded_by_another() {
    let (_d, store) = world("supersede-iv");
    let consumer = person("agent-fleet", PrincipalKind::Agent, &[]);
    let l = failed_task(&store, &consumer, "m1");
    let gen = person("gen-1", PrincipalKind::Agent, &[]);
    open_intervention(&store, &gen, intervention_request("iv-a", &l.diagnosis)).unwrap();
    open_intervention(&store, &gen, intervention_request("iv-b", &l.diagnosis)).unwrap();
    let ev = person("eval-1", PrincipalKind::Human, &["evaluator"]);
    let mut on_inconclusive = intervention_request("iv-c", &l.diagnosis);
    on_inconclusive.withdrawal.on_inconclusive = true;
    open_intervention(&store, &gen, on_inconclusive).unwrap();
    let fail = record_evaluation(
        &store,
        &ev,
        evaluation(
            "iv-a",
            Verdict::Fail,
            true,
            Attribution::Supported,
            "m1",
            None,
        ),
        1,
    )
    .unwrap();
    let rec = load_feedback(&store, &fail.id).unwrap();
    let out = fail_intervention(
        &store,
        &ev,
        "iv-a",
        "i1",
        &[rec],
        Disposition::SupersedeBy("iv-b".into()),
        2,
    )
    .unwrap();
    assert!(matches!(out.status, InterventionStatus::Superseded { ref by, .. } if by == "iv-b"));
    // inconclusive withdraws only when the policy says so
    let inc = record_evaluation(
        &store,
        &ev,
        evaluation(
            "iv-c",
            Verdict::Inconclusive,
            false,
            Attribution::Unknown,
            "m1",
            None,
        ),
        3,
    )
    .unwrap();
    let inc = load_feedback(&store, &inc.id).unwrap();
    assert!(fail_intervention(&store, &ev, "iv-c", "i1", &[inc], Disposition::Withdraw, 4).is_ok());
    let inc_b = record_evaluation(
        &store,
        &ev,
        evaluation(
            "iv-b",
            Verdict::Inconclusive,
            false,
            Attribution::Unknown,
            "m1",
            None,
        ),
        3,
    )
    .unwrap();
    let inc_b = load_feedback(&store, &inc_b.id).unwrap();
    assert_eq!(
        fail_intervention(
            &store,
            &ev,
            "iv-b",
            "i1",
            &[inc_b],
            Disposition::Withdraw,
            4
        )
        .unwrap_err(),
        FeedbackError::NoFailingEvaluation
    );
}

#[test]
fn unknown_outcomes_weak_attribution_duplicates_and_changed_models() {
    let (_d, store) = world("unknowns");
    let consumer = person("agent-fleet", PrincipalKind::Agent, &[]);
    delivery(&store, "dl-1", &["eng"]);
    // A delivery the caller cannot see does not exist for it.
    assert!(matches!(
        record_consumption(&store, &caller(&["sales"]), &consumer, "dl-1", 1),
        Err(FeedbackError::Missing(_))
    ));
    assert!(matches!(
        record_consumption(&store, &caller(&["eng"]), &consumer, "dl-none", 1),
        Err(FeedbackError::Missing(_))
    ));
    // An unauthenticated identity records nothing.
    assert!(matches!(
        record_consumption(
            &store,
            &caller(&["eng"]),
            &Principal::imported("agent-fleet", PrincipalKind::Agent),
            "dl-1",
            1
        ),
        Err(FeedbackError::NotAuthenticated(_))
    ));
    let c = record_consumption(&store, &caller(&["eng"]), &consumer, "dl-1", 1).unwrap();
    assert!(!c.duplicate);
    // The same fact again is the same record: no second confirmation.
    let again = record_consumption(&store, &caller(&["eng"]), &consumer, "dl-1", 99).unwrap();
    assert!(again.duplicate);
    assert_eq!(again.id, c.id);
    // Only the consumer that consumed it declares its use.
    assert!(matches!(
        record_declared_use(
            &store,
            &person("other", PrincipalKind::Agent, &[]),
            &c.id,
            "x",
            2
        ),
        Err(FeedbackError::NotConsumer(_))
    ));
    // A diagnosis is not an action.
    let a = record_action(&store, &consumer, &c.id, "task-7", 3).unwrap();
    assert!(matches!(
        record_diagnosis(&store, &consumer, &c.id, "h", None, Attribution::Unknown, 4),
        Err(FeedbackError::WrongKind { .. })
    ));
    // Unknown result with unknown attribution is a legitimate record; claiming
    // supported attribution for it, or without evidence, is not.
    let report = |result, evidence: Option<Digest>, attribution| OutcomeReport {
        action: a.id.clone(),
        result,
        evidence,
        attribution,
        confounders: confounders("m1"),
    };
    assert!(matches!(
        record_outcome(
            &store,
            &consumer,
            report(
                OutcomeResult::Unknown,
                Some(Digest::of(b"x")),
                Attribution::Supported
            ),
            5
        ),
        Err(FeedbackError::AttributionUnsupported(_))
    ));
    assert!(matches!(
        record_outcome(
            &store,
            &consumer,
            report(OutcomeResult::Failure, None, Attribution::Supported),
            5
        ),
        Err(FeedbackError::AttributionUnsupported(_))
    ));
    let unknown = record_outcome(
        &store,
        &consumer,
        report(OutcomeResult::Unknown, None, Attribution::Unknown),
        5,
    )
    .unwrap();
    let dup = record_outcome(
        &store,
        &consumer,
        report(OutcomeResult::Unknown, None, Attribution::Unknown),
        6,
    )
    .unwrap();
    assert!(dup.duplicate && dup.id == unknown.id);
    // A diagnosis cannot claim more than its outcome.
    let gen = person("gen-1", PrincipalKind::Agent, &[]);
    assert_eq!(
        record_diagnosis(
            &store,
            &gen,
            &unknown.id,
            "h",
            Some(99),
            Attribution::Weak,
            7
        )
        .unwrap_err(),
        FeedbackError::AttributionExceedsOutcome
    );
    let d = record_diagnosis(
        &store,
        &gen,
        &unknown.id,
        "maybe the advice",
        Some(99),
        Attribution::Unknown,
        7,
    )
    .unwrap();

    // Changed models: an evaluation under another model cannot be supported.
    open_intervention(&store, &gen, intervention_request("iv-1", &d.id)).unwrap();
    let ev = person("eval-1", PrincipalKind::Human, &["evaluator"]);
    let iv = load_intervention(&store, "iv-1").unwrap();
    let changed = record_evaluation(
        &store,
        &ev,
        evaluation(
            "iv-1",
            Verdict::Pass,
            true,
            Attribution::Supported,
            "m2",
            None,
        ),
        8,
    )
    .unwrap();
    let changed = load_feedback(&store, &changed.id).unwrap();
    let FeedbackBody::Evaluation {
        attribution,
        confounders_changed,
        ..
    } = &changed.body
    else {
        panic!()
    };
    assert_eq!(*attribution, Attribution::Weak);
    assert_eq!(*confounders_changed, set(&["model"]));
    // Weak attribution may promote at low authority, not high.
    assert!(promotion_gate(&iv, std::slice::from_ref(&changed), AuthorityLevel::Low).is_ok());
    assert_eq!(
        promotion_gate(&iv, &[changed], AuthorityLevel::High).unwrap_err(),
        PromotionRefusal::WeakAttribution
    );
    // Unchanged confounders with evidence and a held-out workload: supported.
    let clean = record_evaluation(
        &store,
        &person("eval-2", PrincipalKind::Human, &["evaluator"]),
        evaluation(
            "iv-1",
            Verdict::Pass,
            true,
            Attribution::Supported,
            "m1",
            None,
        ),
        9,
    )
    .unwrap();
    let clean = load_feedback(&store, &clean.id).unwrap();
    assert!(promotion_gate(&iv, std::slice::from_ref(&clean), AuthorityLevel::High).is_ok());
    // A repeated evaluation is the same record.
    let again = record_evaluation(
        &store,
        &person("eval-2", PrincipalKind::Human, &["evaluator"]),
        evaluation(
            "iv-1",
            Verdict::Pass,
            true,
            Attribution::Supported,
            "m1",
            None,
        ),
        10,
    )
    .unwrap();
    assert!(again.duplicate);
    assert_eq!(again.id, clean.id);
}

#[test]
fn model_confidence_never_authorizes_high_authority_promotion() {
    let (_d, store) = world("confidence");
    let consumer = person("agent-fleet", PrincipalKind::Agent, &[]);
    let l = failed_task(&store, &consumer, "m1");
    let gen = person("gen-1", PrincipalKind::Agent, &[]);
    let iv = open_intervention(&store, &gen, intervention_request("iv-1", &l.diagnosis)).unwrap();
    let ev = person("eval-1", PrincipalKind::Agent, &["evaluator"]);
    // A pass with 100% confidence and no evidence.
    let confident = record_evaluation(
        &store,
        &ev,
        evaluation(
            "iv-1",
            Verdict::Pass,
            false,
            Attribution::Unknown,
            "m1",
            Some(100),
        ),
        1,
    )
    .unwrap();
    let confident = load_feedback(&store, &confident.id).unwrap();
    assert!(promotion_gate(&iv, std::slice::from_ref(&confident), AuthorityLevel::Low).is_ok());
    assert_eq!(
        promotion_gate(&iv, std::slice::from_ref(&confident), AuthorityLevel::High).unwrap_err(),
        PromotionRefusal::ModelConfidenceOnly
    );
    // Nothing at all is not a pass.
    assert_eq!(
        promotion_gate(&iv, &[], AuthorityLevel::Low).unwrap_err(),
        PromotionRefusal::NoIndependentEvaluation
    );
    // An evaluation by the generator is discarded, not counted.
    let forged = FeedbackRecord {
        id: "fb-forged".into(),
        recorded_by: "gen-1".into(),
        recorded_at: 1,
        schema_version: SchemaVersion::default(),
        body: FeedbackBody::Evaluation {
            intervention: "iv-1".into(),
            evaluator: "gen-1".into(),
            verdict: Verdict::Pass,
            evidence: Some(Digest::of(b"x")),
            attribution: Attribution::Supported,
            confounders: confounders("m1"),
            confounders_changed: BTreeSet::new(),
            held_out: true,
            model_confidence: Some(100),
        },
    };
    assert_eq!(
        promotion_gate(&iv, &[forged], AuthorityLevel::High).unwrap_err(),
        PromotionRefusal::NoIndependentEvaluation
    );

    // End to end: a high-authority delegated proposal needs the gate.
    pol(&store, "pol2", &["human", "service"], Some("pol1"));
    let mut r = request(
        "hp",
        "r2",
        TargetClass::Delegated {
            evidence_kinds: set(&["report"]),
        },
    );
    r.target.policy_revision = RevisionId::new("pol2").unwrap();
    r.target.high_authority = true;
    r.origin = CandidateOrigin::Generated {
        executor: "gen-1".into(),
        attested_inputs: true,
    };
    r.required_approvals = BTreeSet::new();
    let p = submit_ok(&store, &gen, r);
    let rules = person("rule-engine", PrincipalKind::Service, &[]);
    let d = any_disclosure();

    assert!(matches!(
        accept(&store, attempt(&p, &rules, &d, None)),
        Err(ProposalError::EvaluationRequired(_))
    ));
    assert!(matches!(
        accept(
            &store,
            attempt(
                &p,
                &rules,
                &d,
                Some(EvaluationEvidence {
                    intervention: &iv,
                    evaluations: &[confident]
                })
            )
        ),
        Err(ProposalError::EvaluationRequired(_))
    ));
    let good = record_evaluation(
        &store,
        &person("eval-2", PrincipalKind::Human, &["evaluator"]),
        evaluation(
            "iv-1",
            Verdict::Pass,
            true,
            Attribution::Supported,
            "m1",
            Some(10),
        ),
        2,
    )
    .unwrap();
    let good = load_feedback(&store, &good.id).unwrap();
    let done = accept(
        &store,
        attempt(
            &p,
            &rules,
            &d,
            Some(EvaluationEvidence {
                intervention: &iv,
                evaluations: &[good],
            }),
        ),
    )
    .unwrap();
    assert_eq!(done.status(), ProposalStatus::Accepted);
    // the intervention is then marked promoted by the accepted proposal only
    let mut bound = intervention_request("iv-2", &l.diagnosis);
    bound.proposal = Some(pid("hp"));
    let iv2 = open_intervention(&store, &gen, bound).unwrap();
    assert!(matches!(
        mark_promoted(&store, &gen, "iv-1", "i1", &done),
        Err(FeedbackError::ProposalMismatch)
    ));
    let promoted = mark_promoted(&store, &gen, "iv-2", &iv2.revision_name(), &done).unwrap();
    assert!(matches!(
        promoted.status,
        InterventionStatus::Promoted { .. }
    ));
}
