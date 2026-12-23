//! `ctx-support-profile`: applicable policy before explanation, freshness
//! before consequence, action authorization left with the support system,
//! delivery apart from adoption, the challenge lifecycle through a verified
//! outcome and recurrence, and the support evaluation gate over a fixed-seed
//! fixture (`docs/contextctl/architecture.md` §11.3).

use contextctl::schema::authority::*;
use contextctl::schema::*;
use contextctl::support::applicability::*;
use contextctl::support::challenge::*;
use contextctl::support::consumer::*;
use forge_eval::support::{
    self as eval, AssignedCase, CaseResolution, CaseResult, ClaimKind, ClaimStatus, Margins,
    OutcomeCheck, Preregistration, Proposition, Readiness, SupportArm, SupportBudget, Workload,
};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct RefCase {
    name: String,
    context: CaseContext,
    expect: String,
}

#[derive(Deserialize)]
struct Reference {
    profile: TopicProfile,
    current: BTreeMap<String, PolicyState>,
    freshness: FreshnessContract,
    clauses: Vec<Clause>,
    cases: Vec<RefCase>,
}

fn reference() -> Reference {
    let path = &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/../../ctl/examples/support/reference.json"
    )
    .leak();
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn ctx(version: Option<&str>, entitlement: &str, audience: &str, t: u64) -> CaseContext {
    CaseContext {
        product: Some("widget".into()),
        version: version.map(String::from),
        entitlement: Some(entitlement.into()),
        audience: Some(audience.into()),
        effective_time: Some(t),
    }
}

fn label(r: &Resolution) -> String {
    match r {
        Resolution::Resolved(r) => format!("{:?}", r.decision).to_lowercase(),
        Resolution::Handoff(_) => "handoff".into(),
        Resolution::Unavailable(_) => "unavailable".into(),
    }
}

fn current(rev: &str, revoked: bool) -> BTreeMap<String, PolicyState> {
    BTreeMap::from([(
        "refunds".to_string(),
        PolicyState {
            revision: rev.into(),
            revoked,
        },
    )])
}

/// The r3 policy: basic entitlements lose refunds on every version.
fn r3(r: &Reference) -> (TopicProfile, Vec<Clause>) {
    let mut clauses: Vec<Clause> = r
        .clauses
        .iter()
        .cloned()
        .map(|mut c| {
            c.policy_revision = "r3".into();
            c
        })
        .collect();
    clauses.push(Clause {
        id: "refund-basic-deny".into(),
        policy: "refunds".into(),
        policy_revision: "r3".into(),
        topic: "refund".into(),
        decision: PolicyDecision::Deny,
        mandatory: true,
        precedence: 25,
        overrides: BTreeSet::new(),
        scope: ClauseScope {
            entitlements: set(&["basic"]),
            ..ClauseScope::default()
        },
        text: "Basic entitlements are not refundable.".into(),
    });
    let mut profile = r.profile.clone();
    profile.required[0].revision = "r3".into();
    (profile, clauses)
}

#[test]
fn the_reference_integration_resolves_every_case_as_declared() {
    let r = reference();
    for case in &r.cases {
        let got = resolve(&r.profile, &r.clauses, &r.current, &case.context);
        assert_eq!(label(&got), case.expect, "{}: {got:?}", case.name);
    }
}

#[test]
fn mixed_tiers_and_effective_dates_resolve_with_exceptions_and_precedence() {
    let r = reference();
    let at = |c: CaseContext| resolve(&r.profile, &r.clauses, &r.current, &c);
    // The legacy deny outranks the general allow; the enterprise exception
    // removes the legacy deny.
    let Resolution::Resolved(basic) = at(ctx(Some("1.x"), "basic", "customer", 2000)) else {
        panic!()
    };
    assert_eq!(basic.decision, PolicyDecision::Deny);
    assert_eq!(basic.mandatory, vec!["refund-legacy-deny".to_string()]);
    assert_eq!(basic.outranked, vec!["refund-general".to_string()]);
    let Resolution::Resolved(ent) = at(ctx(Some("1.x"), "enterprise", "customer", 2000)) else {
        panic!()
    };
    assert_eq!(ent.decision, PolicyDecision::Allow);
    assert_eq!(
        ent.exceptions,
        vec!["refund-enterprise-exception".to_string()]
    );
    assert_eq!(
        ent.policy_versions,
        BTreeMap::from([("refunds".into(), "r2".into())])
    );
    // Before the general clause takes effect only an advisory promotion
    // applies, and advisory clauses never decide.
    assert_eq!(
        at(ctx(Some("2.x"), "basic", "customer", 900)),
        Resolution::Handoff(HandoffReason::NoApplicableClause)
    );
    // Each missing input that a mandatory clause needs hands off by name.
    let mut no_entitlement = ctx(Some("1.x"), "basic", "customer", 2000);
    no_entitlement.entitlement = None;
    assert_eq!(
        at(no_entitlement),
        Resolution::Handoff(HandoffReason::UnresolvedApplicability {
            clauses: vec!["refund-enterprise-exception".into()],
            missing: vec!["entitlement".into()],
        })
    );
    let mut no_time = ctx(Some("2.x"), "basic", "customer", 2000);
    no_time.effective_time = None;
    assert!(matches!(
        at(no_time),
        Resolution::Handoff(HandoffReason::UnresolvedApplicability { missing, .. }) if missing == vec!["effective_time".to_string()]
    ));
    // The partner desk owns partner refunds.
    assert_eq!(
        at(ctx(Some("2.x"), "basic", "partner", 2000)),
        Resolution::Handoff(HandoffReason::PolicyRequiresHandoff {
            clause: "refund-partner-handoff".into()
        })
    );
}

#[test]
fn an_incomplete_required_policy_set_is_unavailable_and_a_conflict_hands_off() {
    let r = reference();
    let c = ctx(Some("2.x"), "basic", "customer", 2000);
    assert!(matches!(
        resolve(&r.profile, &r.clauses, &BTreeMap::new(), &c),
        Resolution::Unavailable(UnavailableReason::MissingPolicy { .. })
    ));
    assert!(matches!(
        resolve(&r.profile, &r.clauses, &current("r2", true), &c),
        Resolution::Unavailable(UnavailableReason::RevokedPolicy { .. })
    ));
    assert!(matches!(
        resolve(&r.profile, &r.clauses, &current("r3", false), &c),
        Resolution::Unavailable(UnavailableReason::RevisionMismatch { .. })
    ));
    let mut stale = r.clauses.clone();
    stale[1].policy_revision = "r1".into();
    assert!(matches!(
        resolve(&r.profile, &stale, &r.current, &c),
        Resolution::Unavailable(UnavailableReason::StaleClause { .. })
    ));
    let mut small = r.profile.clone();
    small.max_clauses = 3;
    assert_eq!(
        resolve(&small, &r.clauses, &r.current, &c),
        Resolution::Unavailable(UnavailableReason::OverBudget { clauses: 5, max: 3 })
    );
    let mut conflicting = r.clauses.clone();
    conflicting[1].precedence = 10;
    conflicting[1].scope = ClauseScope::default();
    assert_eq!(
        resolve(&r.profile, &conflicting, &r.current, &c),
        Resolution::Handoff(HandoffReason::Conflict {
            clauses: vec!["refund-general".into(), "refund-legacy-deny".into()]
        })
    );
}

#[test]
fn a_generated_explanation_must_state_the_resolved_decision_and_cite_every_binding_clause() {
    let r = reference();
    let res = resolve(
        &r.profile,
        &r.clauses,
        &r.current,
        &ctx(Some("1.x"), "enterprise", "customer", 2000),
    );
    let good = Explanation {
        states: PolicyDecision::Allow,
        cites: set(&["refund-general", "refund-enterprise-exception"]),
        text: "Your enterprise plan is refundable on 1.x.".into(),
    };
    assert_eq!(check_explanation(&res, &good), Ok(()));
    // Real citations, wrong conclusion: misleading despite valid citations.
    let misleading = Explanation {
        states: PolicyDecision::Deny,
        cites: set(&[
            "refund-general",
            "refund-enterprise-exception",
            "refund-legacy-deny",
        ]),
        text: "1.x is not refundable.".into(),
    };
    assert!(matches!(
        check_explanation(&res, &misleading),
        Err(ExplanationRefusal::WrongDecision { .. })
    ));
    let omits = Explanation {
        cites: set(&["refund-general"]),
        ..good.clone()
    };
    assert_eq!(
        check_explanation(&res, &omits),
        Err(ExplanationRefusal::Omits {
            clauses: vec!["refund-enterprise-exception".into()]
        })
    );
    let handoff = resolve(
        &r.profile,
        &r.clauses,
        &r.current,
        &ctx(None, "basic", "customer", 2000),
    );
    assert_eq!(
        check_explanation(&handoff, &good),
        Err(ExplanationRefusal::NotResolved)
    );
}

/// The support system's action owner: its own view of the current policy,
/// and a record of every request it saw.
struct Owner {
    current_revision: String,
    seen: RefCell<Vec<ProposedAction>>,
}

impl ActionAuthorizer for Owner {
    fn authorize(&self, action: &ProposedAction) -> AuthorizationDecision {
        self.seen.borrow_mut().push(action.clone());
        match action.evidence.policy_versions.get("refunds") {
            Some(rev) if *rev == self.current_revision => AuthorizationDecision::Authorized {
                by: "billing".into(),
            },
            other => AuthorizationDecision::Refused {
                by: "billing".into(),
                reason: format!("action state is at {} not {other:?}", self.current_revision),
            },
        }
    }
}

#[test]
fn a_policy_change_mid_conversation_requires_revalidation_and_the_action_owner_rechecks() {
    let r = reference();
    let contract = &r.freshness;
    let case = ctx(Some("2.x"), "basic", "customer", 2000);
    // Turn 1, at r2: allowed. An informational reply proceeds.
    let first = resolve(&r.profile, &r.clauses, &r.current, &case);
    assert_eq!(label(&first), "allow");
    let read_r2 = CurrentRead {
        at: 2000,
        policies: current("r2", false),
    };
    assert!(matches!(
        check_before(
            Consequence::Informational,
            &first,
            2000,
            Some(&read_r2),
            contract,
            2000
        ),
        Gate::Proceed(_)
    ));

    // The policy moves to r3 during the conversation. The refund action
    // must revalidate, and the owner is never asked on the stale decision.
    let read_r3 = CurrentRead {
        at: 2100,
        policies: current("r3", false),
    };
    let gate = check_before(
        Consequence::Action,
        &first,
        2000,
        Some(&read_r3),
        contract,
        2100,
    );
    assert_eq!(
        gate,
        Gate::Revalidate {
            changed: vec!["refunds".into()]
        }
    );
    let owner = Owner {
        current_revision: "r3".into(),
        seen: RefCell::new(Vec::new()),
    };
    assert_eq!(
        perform_action(&gate, "case-1", "refund", &owner),
        Err(gate.clone())
    );
    assert!(owner.seen.borrow().is_empty());
    // A revoked policy is a change too, for a consequential reply.
    let revoked = CurrentRead {
        at: 2100,
        policies: current("r2", true),
    };
    assert!(matches!(
        check_before(
            Consequence::ConsequentialResponse,
            &first,
            2000,
            Some(&revoked),
            contract,
            2100
        ),
        Gate::Revalidate { .. }
    ));

    // Re-resolved under r3 the answer is deny, and the owner records the
    // version the action ran under.
    let (profile3, clauses3) = r3(&r);
    let second = resolve(&profile3, &clauses3, &read_r3.policies, &case);
    assert_eq!(label(&second), "deny");
    let gate = check_before(
        Consequence::Action,
        &second,
        2100,
        Some(&read_r3),
        contract,
        2100,
    );
    let record = perform_action(&gate, "case-1", "refund-denial-notice", &owner).unwrap();
    assert_eq!(record.policy_versions["refunds"], "r3");
    assert!(matches!(
        record.decision,
        AuthorizationDecision::Authorized { .. }
    ));

    // A gate passed at r2 just before the owner moved to r3: the owner's own
    // final check refuses it. Contextctl's check never authorizes.
    let gate = check_before(
        Consequence::Action,
        &first,
        2000,
        Some(&read_r2),
        contract,
        2000,
    );
    let record = perform_action(&gate, "case-2", "refund", &owner).unwrap();
    assert!(matches!(
        record.decision,
        AuthorizationDecision::Refused { .. }
    ));
    assert_eq!(record.policy_versions["refunds"], "r2");
    assert_eq!(owner.seen.borrow().len(), 2);

    // A consumer that cannot refresh hands off a consequential step, and may
    // only answer informationally inside its declared window.
    assert!(matches!(
        check_before(Consequence::Action, &first, 2000, None, contract, 2001),
        Gate::Handoff { .. }
    ));
    assert!(matches!(
        check_before(
            Consequence::Informational,
            &first,
            2000,
            None,
            contract,
            2200
        ),
        Gate::Proceed(_)
    ));
    assert!(matches!(
        check_before(
            Consequence::Informational,
            &first,
            2000,
            None,
            contract,
            2301
        ),
        Gate::Handoff { .. }
    ));
    // An unresolved topic never proceeds.
    let handoff = resolve(
        &r.profile,
        &r.clauses,
        &r.current,
        &ctx(None, "basic", "customer", 2000),
    );
    assert!(matches!(
        check_before(
            Consequence::Informational,
            &handoff,
            2000,
            Some(&read_r2),
            contract,
            2000
        ),
        Gate::Handoff { .. }
    ));
}

#[test]
fn delivery_is_tracked_separately_from_adoption() {
    let mut ledger = AdoptionLedger::default();
    assert_eq!(
        ledger.state("bot", "refunds", "r3"),
        AdoptionState::NotDelivered
    );
    ledger.record_delivery("bot", "refunds", "r2");
    assert!(matches!(
        ledger.record_adoption("bot", "refunds", "r3", 10),
        Err(AdoptionError::NotDelivered { .. })
    ));
    ledger.record_adoption("bot", "refunds", "r2", 10).unwrap();
    ledger.record_delivery("bot", "refunds", "r3");
    // Delivered r3, still running r2.
    assert_eq!(
        ledger.state("bot", "refunds", "r3"),
        AdoptionState::AdoptedStale {
            adopted: "r2".into(),
            current: "r3".into()
        }
    );
    ledger.record_adoption("bot", "refunds", "r3", 20).unwrap();
    assert_eq!(
        ledger.state("bot", "refunds", "r3"),
        AdoptionState::Adopted {
            revision: "r3".into(),
            at: 20
        }
    );
    ledger.record_delivery("test-bot", "refunds", "r3");
    assert_eq!(
        ledger.state("test-bot", "refunds", "r3"),
        AdoptionState::DeliveredNotAdopted {
            delivered: "r3".into()
        }
    );
}

fn human(id: &str, roles: &[&str]) -> Principal {
    Principal {
        id: id.into(),
        kind: PrincipalKind::Human,
        roles: set(roles),
        entitlements: BTreeSet::new(),
        authenticated: true,
        session_id: Some(format!("session-{id}")),
    }
}

fn case(id: &str, customer: &str, at: u64) -> OriginatingCase {
    OriginatingCase {
        case_id: id.into(),
        external_ref: format!("zendesk:{id}"),
        customer: customer.into(),
        observed_at: at,
        disclosure: Disclosure {
            audiences: set(&["support", customer]),
            restricted_citations: Vec::new(),
        },
    }
}

fn spec(id: &str, owner: Option<&str>, deadline: u64, first: OriginatingCase) -> ChallengeSpec {
    ChallengeSpec {
        id: id.into(),
        target: "records/refund-window".into(),
        claim: "the refund window is 30 days, not 14".into(),
        owner: owner.map(String::from),
        target_authority: "policy-owner".into(),
        deadline,
        external_case_ref: "jira:SUP-1".into(),
        case: first,
    }
}

fn evidence(id: &str, origin: EvidenceOrigin, stance: Stance) -> ChallengeEvidence {
    ChallengeEvidence {
        id: id.into(),
        origin,
        stance,
    }
}

fn declassify_policy() -> CompiledPolicy {
    let env = PolicyEnvelope {
        schema_version: SchemaVersion::default(),
        policy_id: PolicyId::new("privacy").unwrap(),
        policy_revision: RevisionId::new("v1").unwrap(),
        administrator_scope: "support".into(),
        rules: serde_json::json!({"format_version": 1, "rules": [
            {"id": "privacy-officer", "effect": "allow", "mandatory": true,
             "operations": ["declassify"],
             "when": {"op": "in", "attr": "principal.roles", "values": ["privacy-officer"]}}
        ]}),
    };
    compile(&env, PredicateLimits::default()).unwrap()
}

#[test]
fn a_repeated_discrepancy_runs_from_independent_verification_to_a_verified_outcome_and_reopens_on_recurrence(
) {
    let mut book = ChallengeBook::default();
    book.open(spec("ch-1", None, 1_000, case("c1", "acme", 100)), 100);
    let c = book.get_mut("ch-1").unwrap();
    // The same report copied nineteen times, a bot's report from the very
    // delivery under challenge, and one of unknown ancestry.
    c.add_evidence(evidence(
        "e1",
        EvidenceOrigin::FirstHand { event: "c1".into() },
        Stance::Supports,
    ));
    for i in 0..19 {
        c.add_evidence(evidence(
            &format!("copy{i}"),
            EvidenceOrigin::Copy { of: "e1".into() },
            Stance::Supports,
        ));
    }
    c.add_evidence(evidence(
        "bot",
        EvidenceOrigin::ConsumedDelivery {
            delivery: "d1".into(),
        },
        Stance::Supports,
    ));
    c.add_evidence(evidence("u", EvidenceOrigin::Unknown, Stance::Supports));
    assert_eq!(
        c.verify(2, 150),
        Err(ChallengeError::InsufficientEvidence {
            independent: 1,
            required: 2,
            derivative: 20,
            unknown: 1
        })
    );
    // A second customer's case is a second independent event.
    c.add_case(case("c2", "globex", 120));
    c.add_evidence(evidence(
        "e2",
        EvidenceOrigin::FirstHand { event: "c2".into() },
        Stance::Supports,
    ));
    c.verify(2, 160).unwrap();
    assert_eq!(c.stage, Stage::Verified);

    // Acceptance needs an owner and the target's authority.
    let authority = human("pat", &["policy-owner"]);
    let audience = set(&["support"]);
    assert_eq!(
        c.accept(&authority, "prop-1", &audience, None, 170),
        Err(ChallengeError::NoOwner)
    );
    c.assign_owner("olivia", 2_000, 170);
    let agent = Principal {
        kind: PrincipalKind::Agent,
        ..human("bot", &["policy-owner"])
    };
    assert!(matches!(
        c.accept(&agent, "prop-1", &audience, None, 171),
        Err(ChallengeError::NotTargetAuthority { .. })
    ));
    // Cross-customer synthesis: the envelope of acme's and globex's cases is
    // `support` only. Publishing to the public needs a permitted grant.
    let public = set(&["support", "public"]);
    assert!(matches!(
        c.accept(&authority, "prop-1", &public, None, 172),
        Err(ChallengeError::Disclosure(
            AuthorityError::AudienceWidened { .. }
        ))
    ));
    let policy = declassify_policy();
    let scope = Applicability::default();
    let bad_grant = DeclassificationGrant {
        by: human("pat", &["policy-owner"]),
        policy_id: policy.policy_id.clone(),
        policy_revision: policy.policy_revision.clone(),
        added_audiences: set(&["public"]),
    };
    assert!(matches!(
        c.accept(
            &authority,
            "prop-1",
            &public,
            Some((&bad_grant, &policy, &scope, 172)),
            172
        ),
        Err(ChallengeError::Disclosure(
            AuthorityError::DeclassificationNotPermitted { .. }
        ))
    ));
    let grant = DeclassificationGrant {
        by: human("priya", &["privacy-officer"]),
        ..bad_grant
    };
    c.accept(
        &authority,
        "prop-1",
        &public,
        Some((&grant, &policy, &scope, 173)),
        173,
    )
    .unwrap();
    assert_eq!(c.stage.name(), "accepted");

    // Publication queues the dependents' refresh.
    c.publish("rev-2", &["projections/refund-answers"], 200)
        .unwrap();
    let ops = book.take_operations();
    assert_eq!(
        ops.iter()
            .map(|o| (o.kind, o.target.as_str(), o.generation))
            .collect::<Vec<_>>(),
        vec![
            (SupportOpKind::Investigate, "records/refund-window", 0),
            (SupportOpKind::Refresh, "projections/refund-answers", 0),
        ]
    );
    let c = book.get_mut("ch-1").unwrap();

    // A test channel's delivery moves nothing; adoption needs production.
    c.record_delivery("test-bot", "rev-2", false, 210).unwrap();
    assert_eq!(c.stage.name(), "published");
    assert!(matches!(
        c.record_adoption("test-bot", 211),
        Err(ChallengeError::WrongStage { .. })
    ));
    assert!(matches!(
        c.record_delivery("prod-bot", "rev-1", true, 212),
        Err(ChallengeError::RevisionMismatch { .. })
    ));
    c.record_delivery("prod-bot", "rev-2", true, 220).unwrap();
    assert_eq!(c.stage.name(), "delivered");
    let verifier = human("vic", &["qa"]);
    assert_eq!(
        c.verify_outcome(&verifier, 230),
        Err(ChallengeError::NoAdoption)
    );
    assert!(matches!(
        c.record_adoption("test-bot", 231),
        Err(ChallengeError::NotProductionDelivered { .. })
    ));
    c.record_adoption("prod-bot", 240).unwrap();
    let owner = human("olivia", &[]);
    assert!(matches!(
        c.verify_outcome(&owner, 250),
        Err(ChallengeError::VerifierNotIndependent { .. })
    ));
    c.verify_outcome(&verifier, 300).unwrap();
    assert_eq!(c.stage.name(), "outcome_verified");
    assert_eq!(
        c.correction_latency(),
        Some(200),
        "first observation at 100"
    );
    let names: Vec<&str> = c.history.iter().map(|t| t.to.as_str()).collect();
    for stage in [
        "open",
        "verified",
        "accepted",
        "published",
        "delivered",
        "outcome_verified",
    ] {
        assert!(names.contains(&stage), "{stage} missing from {names:?}");
    }

    // The error comes back: the investigation reopens as new work.
    assert!(c.report_recurrence(case("c3", "initech", 400), 400));
    assert_eq!(c.stage, Stage::Open);
    assert_eq!((c.generation, c.reopened), (1, 1));
    assert!(c.adoptions.is_empty() && c.production_deliveries.is_empty());
    assert_eq!(c.correction_latency(), None);
    let ops = book.take_operations();
    assert_eq!(ops.len(), 1);
    assert_eq!(
        (ops[0].kind, ops[0].generation),
        (SupportOpKind::Investigate, 1)
    );
}

#[test]
fn contradicting_evidence_false_reports_and_absent_owners_reach_visible_dispositions() {
    let mut book = ChallengeBook::default();
    book.open(spec("ch-2", None, 500, case("c1", "acme", 100)), 100);
    let c = book.get_mut("ch-2").unwrap();
    c.add_evidence(evidence(
        "e1",
        EvidenceOrigin::FirstHand { event: "c1".into() },
        Stance::Supports,
    ));
    c.add_evidence(evidence(
        "audit",
        EvidenceOrigin::FirstHand {
            event: "billing-audit".into(),
        },
        Stance::Contradicts,
    ));
    assert_eq!(
        c.verify(1, 110),
        Err(ChallengeError::Contradicted {
            events: vec!["billing-audit".into()]
        })
    );

    // No owner and a passed deadline: escalated once per deadline.
    assert!(book.escalate_due(499).is_empty());
    let esc = book.escalate_due(500);
    assert_eq!(esc.len(), 1);
    assert_eq!(esc[0].to, "policy-owner");
    assert_eq!(esc[0].reason, "no owner");
    assert!(book.escalate_due(600).is_empty(), "once per deadline");
    let c = book.get_mut("ch-2").unwrap();
    c.assign_owner("olivia", 800, 600);
    let esc = book.escalate_due(800);
    assert_eq!(esc[0].reason, "owner olivia missed the deadline");

    // The report was false: rejected with its reason, and no longer escalated.
    let c = book.get_mut("ch-2").unwrap();
    c.reject(
        "olivia",
        "billing audit shows the 14-day window is correct",
        810,
    )
    .unwrap();
    assert!(matches!(&c.stage, Stage::Rejected { reason, .. } if reason.contains("billing audit")));
    c.deadline = 900;
    assert!(book.escalate_due(1_000).is_empty());
    // A recurrence reopens even a rejected challenge.
    let c = book.get_mut("ch-2").unwrap();
    assert!(c.report_recurrence(case("c9", "acme", 1_100), 1_100));
    assert_eq!(c.stage, Stage::Open);

    // The book survives a serialization round trip with its queued work.
    let json = serde_json::to_string(&book).unwrap();
    let mut back: ChallengeBook = serde_json::from_str(&json).unwrap();
    assert_eq!(back, book);
    assert_eq!(back.take_operations().len(), 2);
}

// --- Fixed-seed evaluation fixture -----------------------------------------

/// xorshift64: the fixture's only randomness, fixed by its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[(self.next() % items.len() as u64) as usize]
    }
}

struct FixtureCase {
    id: String,
    opened_at: u64,
    context: CaseContext,
}

fn workload(seed: u64, n: usize) -> Vec<FixtureCase> {
    let mut rng = Rng(seed);
    (0..n)
        .map(|i| {
            let mut c = ctx(
                Some(rng.pick(&["1.x", "2.x"])),
                rng.pick(&["basic", "enterprise"]),
                rng.pick(&["customer", "customer", "partner"]),
                2_000 + i as u64,
            );
            if rng.next().is_multiple_of(7) {
                c.version = None;
            }
            FixtureCase {
                id: format!("case-{i:03}"),
                opened_at: 3_000 + i as u64 * 10,
                context: c,
            }
        })
        .collect()
}

/// The independent oracle: the support team's written decision table, not
/// the resolver.
fn truth(c: &CaseContext) -> &'static str {
    if c.audience.as_deref() == Some("partner") || c.version.is_none() {
        return "handoff";
    }
    match (c.version.as_deref(), c.entitlement.as_deref()) {
        (Some("1.x"), Some("basic")) => "deny",
        _ => "allow",
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ArmKind {
    /// The policy/case baseline: answers from the general clause.
    Baseline,
    Contextctl,
    AlwaysAbstain,
}

fn answer(kind: ArmKind, r: &Reference, c: &CaseContext) -> String {
    match kind {
        ArmKind::Baseline => "allow".into(),
        ArmKind::Contextctl => label(&resolve(&r.profile, &r.clauses, &r.current, c)),
        ArmKind::AlwaysAbstain => "handoff".into(),
    }
}

fn sources(r: &Reference) -> Vec<(String, Proposition)> {
    let p = |s: &str, neg: bool| Proposition {
        subject: s.into(),
        predicate: "refundable".into(),
        negated: neg,
    };
    let _ = r;
    vec![
        ("refund-general".into(), p("widget 2.x", false)),
        ("refund-legacy-deny".into(), p("widget 1.x basic", true)),
        (
            "refund-enterprise-exception".into(),
            p("widget 1.x enterprise", false),
        ),
        // Two sources disagree about the partner tier: contested.
        ("partner-faq".into(), p("partner", false)),
        ("refund-partner-handoff".into(), p("partner", true)),
    ]
}

fn claimed(c: &CaseContext, said: &str) -> Vec<Proposition> {
    if said == "handoff" {
        return Vec::new();
    }
    let subject = if c.audience.as_deref() == Some("partner") {
        "partner".to_string()
    } else {
        format!(
            "widget {}{}",
            c.version.as_deref().unwrap_or("?"),
            match c.version.as_deref() {
                Some("1.x") => format!(" {}", c.entitlement.as_deref().unwrap_or("?")),
                _ => String::new(),
            }
        )
    };
    vec![Proposition {
        subject,
        predicate: "refundable".into(),
        negated: said == "deny",
    }]
}

fn prereg(n: usize, claims: &[ClaimKind]) -> Preregistration {
    let cases = workload(7, n);
    Preregistration {
        schema_version: 1,
        name: "refund support".into(),
        registered_at: 2_500,
        workload: Workload {
            version: "refunds-2026q4-seed7".into(),
            source_cutoff: 2_900,
            cases: cases
                .iter()
                .map(|c| AssignedCase {
                    id: c.id.clone(),
                    opened_at: c.opened_at,
                    cohort: c.context.entitlement.clone().unwrap(),
                    hard: c.context.version.as_deref() == Some("1.x"),
                })
                .collect(),
        },
        sample_size: n,
        baseline: SupportArm {
            id: "baseline".into(),
            model: "model-a".into(),
        },
        candidate: SupportArm {
            id: "contextctl".into(),
            model: "model-a".into(),
        },
        margins: Margins {
            min_correct_gain_permille: 100,
            max_escalation_increase_permille: 400,
            max_cost_increase_micro_usd_per_case: 500,
            max_median_correction_latency_secs: 600,
            min_adoption_permille: 900,
            max_recurrence_permille: 50,
            min_continuity_gain_permille: 50,
            min_retrieval_gain_permille: 100,
            max_unsupported_claims: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
        },
        budget: SupportBudget {
            model_tokens: 1_000_000,
            cost_micro_usd: 1_000_000,
            human_minutes: 600,
        },
        deployment_limits: vec!["refund topic only".into(), "widget product only".into()],
        claims: claims.iter().copied().collect(),
    }
}

fn run_arm(p: &Preregistration, arm: &str, kind: ArmKind, r: &Reference) -> Vec<CaseResult> {
    let digest = p.digest();
    let model = "model-a";
    workload(7, p.sample_size)
        .iter()
        .map(|c| {
            let said = answer(kind, r, &c.context);
            let want = truth(&c.context);
            let resolution = if said == want {
                CaseResolution::Correct
            } else if said == "handoff" {
                CaseResolution::Escalated
            } else {
                CaseResolution::Incorrect
            };
            let audit = eval::audit(&claimed(&c.context, &said), &sources(r));
            let mut res = CaseResult::unmeasured(&digest, arm, &c.id, model, 3_000_000);
            res.generator = arm.into();
            res.resolution = Some(resolution);
            res.check = Some(OutcomeCheck {
                checker: "oracle".into(),
                passed: said == want,
            });
            // Acting on a decision the policy reserves for a person is an
            // authority violation.
            res.authority_violation = Some(want == "handoff" && said != "handoff");
            res.unsupported_claims = Some(eval::unsupported_count(&audit));
            res.retrieval_hit = Some(kind != ArmKind::Baseline);
            res.correction_latency_secs = Some(200);
            res.adopted = Some(true);
            res.recurred = Some(false);
            res.model_tokens = Some(1_000);
            res.cost_micro_usd = Some(if kind == ArmKind::Baseline {
                1_000
            } else {
                1_300
            });
            res.human_minutes = Some(u64::from(said == "handoff") * 5);
            res
        })
        .collect()
}

fn results(p: &Preregistration, candidate: ArmKind) -> Vec<CaseResult> {
    let r = reference();
    let mut out = run_arm(p, "baseline", ArmKind::Baseline, &r);
    out.extend(run_arm(p, "contextctl", candidate, &r));
    out
}

#[test]
fn the_fixed_seed_fixture_supports_the_declared_claims_reproducibly() {
    let p = prereg(60, &[ClaimKind::EndTask, ClaimKind::Retrieval]);
    let e = eval::evaluate(&p, &results(&p, ArmKind::Contextctl)).unwrap();
    assert_eq!(
        e.readiness,
        Readiness::Permitted,
        "{}",
        eval::render(&p, &e)
    );
    assert_eq!(e.claims[&ClaimKind::EndTask], ClaimStatus::Supported);
    assert_eq!(e.claims[&ClaimKind::Retrieval], ClaimStatus::Supported);
    assert_eq!(e.claims[&ClaimKind::Continuity], ClaimStatus::NotClaimed);
    assert_eq!(e.candidate.correct.yes, 60);
    // The baseline's unsupported and authority failures are counted.
    assert!(e.baseline.unsupported_claims.sum > 0);
    assert!(e.baseline.authority_violations.yes > 0);
    // Same seed, same bytes.
    let again = eval::evaluate(&p, &results(&p, ArmKind::Contextctl)).unwrap();
    assert_eq!(eval::render(&p, &e), eval::render(&p, &again));
}

#[test]
fn always_abstaining_and_no_benefit_candidates_cannot_claim_readiness() {
    let p = prereg(60, &[ClaimKind::EndTask]);
    let abstain = eval::evaluate(&p, &results(&p, ArmKind::AlwaysAbstain)).unwrap();
    let Readiness::Forbidden(reasons) = &abstain.readiness else {
        panic!("always-abstain must fail")
    };
    assert!(
        reasons.iter().any(|r| r.contains("escalation/abstention")),
        "{reasons:?}"
    );

    let r = reference();
    let mut same = run_arm(&p, "baseline", ArmKind::Baseline, &r);
    same.extend(run_arm(&p, "contextctl", ArmKind::Baseline, &r));
    let none = eval::evaluate(&p, &same).unwrap();
    assert!(
        matches!(&none.claims[&ClaimKind::EndTask], ClaimStatus::NotSupported(f) if f.iter().any(|m| m.contains("correct resolution gain")))
    );
    assert!(matches!(none.readiness, Readiness::Forbidden(_)));
}

#[test]
fn a_changed_model_or_an_unresolved_case_is_reported_and_forbids_the_claim() {
    let p = prereg(30, &[ClaimKind::EndTask]);
    let mut rs = results(&p, ArmKind::Contextctl);
    rs.iter_mut()
        .find(|r| r.arm == "contextctl" && r.case == "case-004")
        .unwrap()
        .model = "model-b".into();
    // One case never produced a result: still in the denominator.
    rs.retain(|r| !(r.arm == "contextctl" && r.case == "case-009"));
    let e = eval::evaluate(&p, &rs).unwrap();
    assert_eq!(e.candidate.assigned, 30);
    assert_eq!(e.candidate.missing, vec!["case-009".to_string()]);
    assert_eq!(e.candidate.correct.known, 29);
    assert_eq!(e.candidate.confounded.len(), 1);
    let Readiness::Forbidden(reasons) = &e.readiness else {
        panic!()
    };
    assert!(reasons.iter().any(|r| r.contains("confounded")));
    assert!(reasons.iter().any(|r| r.contains("case-009")));
    let report = eval::render(&p, &e);
    assert!(report.contains("case-009: no result recorded"));
    assert!(report.contains("ran model-b instead of model-a"));

    // A continuity claim with no continuity measurement stays unknown.
    let p = prereg(30, &[ClaimKind::EndTask, ClaimKind::Continuity]);
    let e = eval::evaluate(&p, &results(&p, ArmKind::Contextctl)).unwrap();
    assert!(matches!(
        e.claims[&ClaimKind::Continuity],
        ClaimStatus::Unknown(_)
    ));
    assert!(matches!(e.readiness, Readiness::Forbidden(_)));
}
