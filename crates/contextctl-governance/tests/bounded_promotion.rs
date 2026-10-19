//! `ctx-bounded-maintenance`: a contradiction found by bounded maintenance
//! reaches a record only through guarded proposal acceptance. Repeated
//! investigation is one proposal, refresh activity changes no record, and an
//! automatic route without delegation cannot accept it
//! (`docs/contextctl/architecture.md` §10).

use contextctl::propagation::{
    Finding, Ledger, Limits, OpKind, ProposalRequest, Trigger, WorkResult,
};
use contextctl::retrieval::{publish_revision, RevisionDoc};
use contextctl::schema::authority::{ApprovalBinding, Principal, PrincipalKind};
use contextctl::schema::{
    Applicability, AuthorityClass, Containment, Derivation, Digest, Disclosure, Identifier,
    NamespaceId, PayloadRef, PolicyEnvelope, PolicyId, ProposalId, ProposalStatus, Provenance,
    RecordId, RevisionEnvelope, RevisionId, SchemaVersion,
};
use contextctl::store::NamespaceStore;
use contextctl_governance::proposals::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn principal(id: &str, kind: PrincipalKind, roles: &[&str]) -> Principal {
    Principal {
        id: id.into(),
        kind,
        roles: set(roles),
        entitlements: BTreeSet::new(),
        authenticated: true,
        session_id: Some(format!("s-{id}")),
    }
}

fn publish(store: &NamespaceStore, id: &str, rev: &str, text: &str) {
    let doc = RevisionDoc {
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
                audiences: set(&["eng"]),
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
    };
    let head = store.head(&format!("records/{id}"));
    publish_revision(store, &doc, Some(head.as_deref()), "test").unwrap();
}

fn world() -> NamespaceStore {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-bounded-promotion-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    let policy = PolicyEnvelope {
        schema_version: SchemaVersion::default(),
        policy_id: PolicyId::new("pol").unwrap(),
        policy_revision: RevisionId::new("pol1").unwrap(),
        administrator_scope: "admins".into(),
        rules: json!({
            "format_version": 1,
            "rules": [
                {"id": "submit", "effect": "allow", "operations": ["submit"],
                 "when": {"op": "present", "attr": "principal.id"}},
                {"id": "accept", "effect": "allow", "operations": ["accept"],
                 "when": {"op": "in", "attr": "principal.kind", "values": ["human"]}},
            ]
        }),
    };
    publish_policy(&store, &policy, None, "admin").unwrap();
    publish(&store, "runbook", "r1", "step 3: restart widgetlib");
    publish(
        &store,
        "report",
        "e1",
        "restarting widgetlib no longer helps",
    );
    store
}

/// The bridge a maintenance host runs for each proposal request it holds.
fn submission(request: &ProposalRequest) -> SubmitRequest {
    let f = &request.finding;
    SubmitRequest {
        proposal_id: ProposalId::new(&request.id).unwrap(),
        target: TargetSpec {
            record: RecordId::new(&f.record).unwrap(),
            section: None,
            class: TargetClass::Ordinary,
            policy_id: PolicyId::new("pol").unwrap(),
            policy_revision: RevisionId::new("pol1").unwrap(),
            min_independent_origins: 0,
            high_authority: false,
        },
        expected_bases: BTreeMap::from([(f.record.clone(), Some(f.base_revision.clone()))]),
        new_revision: RevisionId::new("r2").unwrap(),
        candidate_text: f.claim.clone(),
        candidate_authority: AuthorityClass {
            class: "canonical".into(),
            permitted_operations: BTreeSet::new(),
        },
        applicability: Applicability::default(),
        evidence: f
            .evidence
            .iter()
            .map(|e| EvidenceItem {
                record: RecordId::new(e).unwrap(),
                revision: RevisionId::new("e1").unwrap(),
                kind: "report".into(),
            })
            .collect(),
        cluster: None,
        inputs: vec![],
        output_disclosure: Disclosure::default(),
        declassification: None,
        origin: CandidateOrigin::Generated {
            executor: "investigator".into(),
            attested_inputs: true,
        },
        required_approvals: set(&["owner"]),
    }
}

#[test]
fn repeated_investigation_is_one_pending_proposal_and_only_guarded_acceptance_changes_the_record() {
    let store = world();
    let disclosure = |_: &InputRef| Some(Disclosure::default());
    let maintainer = principal("maintenance", PrincipalKind::Agent, &[]);
    let mut ledger = Ledger::new(
        "ctl",
        Limits {
            max_queue: 8,
            max_depth: 4,
            max_calls_per_root: 10,
            max_cost_per_root: 10,
            max_retries: 1,
        },
    );
    let finding = Finding {
        record: "runbook".into(),
        base_revision: "r1".into(),
        claim: "step 3: reinstall widgetlib".into(),
        evidence: set(&["report"]),
    };
    for revision in ["p1", "p2", "p3", "p4", "p5"] {
        ledger.admit(Trigger::rule(
            OpKind::Investigate,
            "runbook",
            "policy",
            revision,
            store.head_commit_seq(),
            "maintenance:ctl",
        ));
        for w in ledger.dispatch(4) {
            ledger
                .complete(w.token, 1, WorkResult::Contradiction(finding.clone()))
                .unwrap();
        }
        // The host submits every request it holds on every pass.
        for request in ledger.proposal_requests() {
            let _ = submit(&store, &maintainer, submission(request), &disclosure, 10);
        }
        assert_eq!(store.head("records/runbook").as_deref(), Some("r1"));
    }
    let requests: Vec<_> = ledger.proposal_requests().cloned().collect();
    assert_eq!(requests.len(), 1, "five investigations, one request");
    let id = ProposalId::new(&requests[0].id).unwrap();
    let proposal = load_proposal(&store, &id).unwrap();
    assert_eq!(proposal.status(), ProposalStatus::Pending);
    assert_eq!(proposal.revision_name(), "r1", "submitted once");

    // Neither the maintainer nor any automatic route may accept it.
    let refused = accept(
        &store,
        AcceptRequest {
            proposal_id: id.clone(),
            expected_revision: "r1".into(),
            acceptance: Acceptance::Automatic {
                service: maintainer.clone(),
            },
            disclosure: &disclosure,
            evaluation: None,
            now: 50,
        },
    );
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(store.head("records/runbook").as_deref(), Some("r1"));

    // An independent human owner accepts through the guard.
    let alice = principal("alice", PrincipalKind::Human, &["owner"]);
    let binding = ApprovalBinding {
        approver: alice.clone(),
        proposal_id: id.clone(),
        candidate_digest: proposal.envelope.candidate_digest.clone(),
        policy_id: proposal.target.policy_id.clone(),
        policy_revision: proposal.target.policy_revision.clone(),
        approved_at: 60,
    };
    let done = accept(
        &store,
        AcceptRequest {
            proposal_id: id,
            expected_revision: "r1".into(),
            acceptance: Acceptance::Humans {
                bindings: vec![binding],
                authenticated: vec![alice],
            },
            disclosure: &disclosure,
            evaluation: None,
            now: 60,
        },
    )
    .unwrap();
    assert_eq!(done.status(), ProposalStatus::Accepted);
    assert_eq!(store.head("records/runbook").as_deref(), Some("r2"));
}
