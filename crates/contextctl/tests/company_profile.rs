//! `ctx-company-profile`: the versioned reference profile, overlapping
//! domains with conflicting guidance and revoked evidence under distinct
//! audiences, the import → delivery → observed failure → evaluated
//! correction → later use journey with withdrawal and stewardship, and the
//! company evaluation gate over a fixed-seed fixture
//! (`docs/contextctl/architecture.md` §11.2).

use contextctl::company::lifecycle::*;
use contextctl::company::overlap::*;
use contextctl::company::profile::*;
use contextctl::schema::authority::{Principal, PrincipalKind};
use forge_eval::company::{
    self as company_eval, CompanyPreregistration, CompanyResults, DeclaredIntervention,
    InterventionOutcome, MaintenanceBudget as EvalBudget, COMPANY_PREREG_VERSION,
};
use forge_eval::support::{
    self as eval, AssignedCase, CaseResolution, CaseResult, ClaimKind, Margins, OutcomeCheck,
    Preregistration, Proposition, Readiness, SupportArm, SupportBudget, Workload,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Reference {
    profile: CompanyProfile,
    graph: KnowledgeGraph,
    readers: BTreeMap<String, Reader>,
}

fn reference() -> Reference {
    let path = &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/../../ctl/examples/company/reference.json"
    )
    .leak();
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn principal(id: &str, kind: PrincipalKind, roles: &[&str], authenticated: bool) -> Principal {
    Principal {
        id: id.into(),
        kind,
        roles: roles.iter().map(|s| s.to_string()).collect(),
        entitlements: BTreeSet::new(),
        authenticated,
        session_id: authenticated.then(|| format!("s-{id}")),
    }
}

fn human(id: &str, roles: &[&str]) -> Principal {
    principal(id, PrincipalKind::Human, roles, true)
}

// --- the reference profile --------------------------------------------------

#[test]
fn the_reference_profile_is_versioned_and_declares_every_part_of_each_domain() {
    let path = &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/../../ctl/examples/company/reference.json"
    )
    .leak();
    let text = std::fs::read_to_string(path).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    let p = CompanyProfile::from_json(&doc["profile"].to_string()).unwrap();
    assert_eq!(p.schema_version, COMPANY_PROFILE_SCHEMA);
    assert!(!p.version.is_empty());
    for d in &p.domains {
        assert!(!d.owners.is_empty(), "{}", d.id);
        assert!(!d.imports.is_empty(), "{}", d.id);
        assert!(!d.challenge_routing.is_empty(), "{}", d.id);
        assert!(d.promotion(KnowledgeLevel::Guidance).is_some(), "{}", d.id);
        assert!(!d.channels.is_empty(), "{}", d.id);
        assert!(d.budget.max_operations > 0, "{}", d.id);
    }
    let fin = p.domain("finance").unwrap();
    assert!(fin.lease("expense-desk-notes").is_some());
    assert_eq!(fin.route("per_diem").authority_role, "finance-controller");
    assert_eq!(fin.route("anything-else").authority_role, "finance-steward");
    assert_eq!(
        p.overlap("people", "finance").unwrap().arbiter_role,
        "policy-council"
    );
}

#[test]
fn a_profile_that_cannot_be_run_is_refused_with_every_reason() {
    let mut p = reference().profile;
    p.schema_version = 9;
    p.version.clear();
    let fin = &mut p.domains[0];
    fin.owners.clear();
    fin.challenge_routing.retain(|r| r.topic != "*");
    fin.promotions[1].requires_human = false;
    fin.leases.push(ObservationLease {
        source: "erp-policy-register".into(),
        lease_secs: 10,
    });
    fin.channels.push(fin.channels[0].clone());
    p.overlaps.push(Overlap {
        domains: ["finance".into(), "legal".into()],
        arbiter_role: "council".into(),
    });
    let issues = p.validate().join("\n");
    for needle in [
        "unsupported schema_version 9",
        "no version",
        "finance: no owner",
        "no default `*` route",
        "promotion to authoritative without a human evaluator",
        "both authoritative and observed",
        "channel \"employee-assistant\" is declared twice",
        "undeclared domain \"legal\"",
    ] {
        assert!(issues.contains(needle), "{needle} missing from:\n{issues}");
    }
    assert!(CompanyProfile::from_json(&serde_json::to_string(&p).unwrap()).is_err());
}

// --- overlapping domains -----------------------------------------------------

#[test]
fn overlapping_domains_expand_by_each_readers_own_rights_and_keep_the_conflict_visible() {
    let r = reference();
    let (p, g) = (&r.profile, &r.graph);
    let employee = &r.readers["employee"];
    let analyst = &r.readers["finance-analyst"];
    let partner = &r.readers["hr-partner"];

    let e = expand(p, g, "travel-overview", employee).unwrap();
    assert_eq!(
        e.reached,
        vec!["fin-remote-stipend", "hr-remote-stipend", "expense-codes"]
    );
    // Both audience-restricted evidence records are counted, never named.
    assert_eq!(e.not_authorized, 2);
    assert!(e.withheld.contains(&Withheld::Revoked {
        record: "old-stipend-memo".into()
    }));
    assert!(e.withheld.contains(&Withheld::Ungoverned {
        from: "travel-overview".into(),
        to: "draft-notes".into()
    }));
    assert_eq!(e.conflicts.len(), 1);
    let c = &e.conflicts[0];
    assert_eq!(c.subject, "remote_stipend");
    assert_eq!(c.positions["fin-remote-stipend"].1, "500");
    assert_eq!(c.positions["hr-remote-stipend"].1, "300");

    // The finance analyst reaches the finance memo and not the HR minutes;
    // the HR partner the reverse. Revoked evidence stays withheld for both.
    let a = expand(p, g, "travel-overview", analyst).unwrap();
    assert!(a.reached.contains(&"fin-stipend-memo".to_string()));
    assert!(!a.reached.contains(&"hr-board-minutes".to_string()));
    assert_eq!(a.not_authorized, 1);
    let h = expand(p, g, "travel-overview", partner).unwrap();
    assert!(h.reached.contains(&"hr-board-minutes".to_string()));
    assert!(!h.reached.contains(&"fin-stipend-memo".to_string()));
    for x in [&e, &a, &h] {
        assert!(!x.reached.contains(&"old-stipend-memo".to_string()));
    }

    // Expansion never broadens: every reached record carries an audience
    // the reader already holds.
    for reader in r.readers.values() {
        let x = expand(p, g, "travel-overview", reader).unwrap();
        for id in &x.reached {
            assert!(reader.audiences.contains(&g.records[id].audience), "{id}");
        }
    }
    // A reader without the overview's audience cannot start.
    let outsider = Reader {
        principal: "contractor".into(),
        audiences: BTreeSet::from(["finance-staff".to_string()]),
    };
    assert_eq!(
        expand(p, g, "travel-overview", &outsider).unwrap_err(),
        OverlapError::NotAuthorized("travel-overview".into())
    );

    // A shared record has one ID in both domains and decides without
    // conflict; the stipend is conflicted for every reader.
    match decide(p, g, "expense_codes", employee) {
        Decision::Decided {
            decision, records, ..
        } => {
            assert_eq!(decision, "ledger-v2");
            assert_eq!(records, vec!["expense-codes"]);
            assert_eq!(g.records["expense-codes"].domains.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    for reader in r.readers.values() {
        assert!(matches!(
            decide(p, g, "remote_stipend", reader),
            Decision::Conflicted { .. }
        ));
    }
}

#[test]
fn a_conflict_stays_open_until_an_authorized_resolution_and_reopens_on_new_guidance() {
    let r = reference();
    let p = &r.profile;
    let mut g = r.graph.clone();
    let employee = &r.readers["employee"];

    let agent = principal("bot", PrincipalKind::Agent, &["policy-council"], true);
    let stale = principal(
        "council-1",
        PrincipalKind::Human,
        &["policy-council"],
        false,
    );
    let fin_owner = human("fin-owner", &[]);
    for who in [&agent, &stale, &fin_owner] {
        let err = g
            .resolve(p, "remote_stipend", "fin-remote-stipend", who, 10)
            .unwrap_err();
        assert!(matches!(err, OverlapError::NotArbiter { .. }), "{err}");
    }
    assert!(matches!(
        decide(p, &g, "remote_stipend", employee),
        Decision::Conflicted { .. }
    ));
    assert!(matches!(
        g.resolve(p, "expense_codes", "expense-codes", &fin_owner, 10),
        Err(OverlapError::NoConflict(_))
    ));

    let council = human("council-1", &["policy-council"]);
    g.resolve(p, "remote_stipend", "fin-remote-stipend", &council, 11)
        .unwrap();
    assert_eq!(
        decide(p, &g, "remote_stipend", employee),
        Decision::Decided {
            decision: "500".into(),
            records: vec!["fin-remote-stipend".into()],
            resolved_by: Some("council-1".into()),
        }
    );
    assert!(expand(p, &g, "travel-overview", employee)
        .unwrap()
        .conflicts
        .is_empty());

    // New conflicting guidance reopens the conflict: the resolution covered
    // exactly the records it saw.
    g.insert(SharedRecord {
        id: "hr-remote-stipend-2027".into(),
        kind: RecordKind::Guidance,
        domains: BTreeSet::from(["people".to_string()]),
        audience: "hr-staff".into(),
        revoked: false,
        subject: Some("remote_stipend".into()),
        decision: Some("350".into()),
    });
    match decide(p, &g, "remote_stipend", employee) {
        Decision::Conflicted { conflict } => {
            // The employee cannot see the new record, but it still counts.
            assert_eq!(conflict.hidden, 1);
            assert_eq!(conflict.positions.len(), 2);
        }
        other => panic!("{other:?}"),
    }

    // Revoking the winner never restores it through the old resolution.
    let mut g2 = r.graph.clone();
    g2.resolve(p, "remote_stipend", "fin-remote-stipend", &council, 11)
        .unwrap();
    g2.records.get_mut("fin-remote-stipend").unwrap().revoked = true;
    match decide(p, &g2, "remote_stipend", employee) {
        Decision::Decided {
            decision,
            resolved_by,
            ..
        } => {
            assert_eq!(decision, "300");
            assert_eq!(resolved_by, None);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn supersession_hides_old_guidance_only_when_governed() {
    let r = reference();
    let p = &r.profile;
    let mut g = r.graph.clone();
    let employee = &r.readers["employee"];
    g.insert(SharedRecord {
        id: "expense-codes-v3".into(),
        kind: RecordKind::Guidance,
        domains: BTreeSet::from(["finance".to_string(), "people".to_string()]),
        audience: "employees".into(),
        revoked: false,
        subject: Some("expense_codes".into()),
        decision: Some("ledger-v3".into()),
    });
    let mut rel = Relationship {
        from: "expense-codes-v3".into(),
        to: "expense-codes".into(),
        kind: RelationKind::Supersedes,
        approvals: BTreeSet::from(["fin-owner".to_string()]),
    };
    g.relationships.push(rel.clone());
    // Approved by finance only: the people domain never agreed, so the two
    // guidance records conflict instead of one silently replacing the other.
    assert!(matches!(
        decide(p, &g, "expense_codes", employee),
        Decision::Conflicted { .. }
    ));
    g.relationships.pop();
    rel.approvals.insert("hr-owner".into());
    g.relationships.push(rel);
    match decide(p, &g, "expense_codes", employee) {
        Decision::Decided { decision, .. } => assert_eq!(decision, "ledger-v3"),
        other => panic!("{other:?}"),
    }
}

// --- the journey ---------------------------------------------------------------

const DAY: u64 = 86_400;

struct Journey {
    profile: CompanyProfile,
    ledger: DomainLedger,
}

impl Journey {
    fn cfg(&self) -> DomainConfig {
        self.profile.domain("finance").unwrap().clone()
    }
}

fn charge(at: u64, what: &str, tokens: u64, cost: u64, minutes: u64) -> CostEntry {
    CostEntry {
        at,
        what: what.into(),
        model_tokens: tokens,
        cost_micro_usd: cost,
        human_minutes: minutes,
    }
}

/// Import, deliver, observe two failures, propose and evaluate a
/// correction, accept it and use it again. Returns the journey at the point
/// the correction has been delivered.
fn accepted_journey() -> Journey {
    let profile = reference().profile;
    let cfg = profile.domain("finance").unwrap().clone();
    let mut ledger = DomainLedger::new(&cfg);
    let mut j = || -> Result<(), LifecycleError> {
        assert_eq!(
            ledger.import(&cfg, "erp-policy-register", "per_diem", "per diem is 60", 0)?,
            1
        );
        let d1 = ledger.deliver(&cfg, "employee-assistant", "assistant", "per_diem", 100)?;
        let d2 = ledger.deliver(&cfg, "finance-desk", "desk", "per_diem", 200)?;
        ledger.charge(&cfg, charge(150, "import review", 1_000, 500, 10))?;
        ledger.report_failure(
            &cfg,
            &d1.id,
            "claim-881",
            "per_diem",
            "reimbursement rejected: 75 is the 2026 rate",
            1_000,
        )?;
        ledger.report_failure(
            &cfg,
            &d2.id,
            "claim-902",
            "per_diem",
            "audit flagged 60 as superseded",
            1_100,
        )?;
        ledger.propose(
            InterventionSpec {
                id: "i1".into(),
                record: "per_diem".into(),
                failures: vec!["claim-881".into(), "claim-902".into()],
                hypothesis: "the register lags the 2026 per-diem change".into(),
                proposer: "agent-a".into(),
                statement: "per diem is 75".into(),
                level: KnowledgeLevel::Authoritative,
                evaluation_plan: "replay the two rejected claims against the 2026 rate card".into(),
                withdrawal: WithdrawalPolicy::RevertTo { revision: 1 },
            },
            1_200,
        )?;
        ledger.charge(&cfg, charge(1_200, "diagnosis", 4_000, 2_000, 15))?;
        Ok(())
    };
    j().unwrap();
    Journey { profile, ledger }
}

fn evaluate_and_accept(j: &mut Journey) -> u32 {
    let cfg = j.cfg();
    let reviewer = human("reviewer-b", &["finance-reviewer"]);
    j.ledger
        .evaluate(&cfg, "i1", &reviewer, true, "replayed both claims", 1_300)
        .unwrap();
    let controller = human("controller", &["finance-controller"]);
    let n = j.ledger.accept(&cfg, "i1", &controller, 1_400).unwrap();
    j.ledger
        .charge(&cfg, charge(1_400, "evaluation and acceptance", 0, 0, 30))
        .unwrap();
    n
}

#[test]
fn the_journey_runs_from_import_through_an_evaluated_correction_to_later_use() {
    let mut j = accepted_journey();
    let cfg = j.cfg();
    let l = &j.ledger;
    // Both failures were routed by topic to the declared authority.
    assert!(l
        .failures
        .iter()
        .all(|f| f.route.authority_role == "finance-controller" && f.deadline == f.at + 7_200));
    assert_eq!(
        l.interventions["i1"].affected_consumers,
        BTreeSet::from(["assistant".to_string(), "desk".to_string()])
    );

    // The proposer cannot evaluate; an agent cannot evaluate an
    // authoritative correction; an unauthenticated reviewer cannot either.
    let mut l = j.ledger.clone();
    let proposer = human("agent-a", &["finance-reviewer"]);
    assert!(matches!(
        l.evaluate(&cfg, "i1", &proposer, true, "", 1_300),
        Err(LifecycleError::NotIndependent { .. })
    ));
    let model = principal("model-x", PrincipalKind::Agent, &["finance-reviewer"], true);
    let err = l.evaluate(&cfg, "i1", &model, true, "0.99 confident", 1_300);
    assert!(err.unwrap_err().to_string().contains("to be a human"));
    let replayed = principal(
        "reviewer-b",
        PrincipalKind::Human,
        &["finance-reviewer"],
        false,
    );
    assert!(matches!(
        l.evaluate(&cfg, "i1", &replayed, true, "", 1_300),
        Err(LifecycleError::NotAuthorized { .. })
    ));
    // Accepting before evaluation is refused.
    let controller = human("controller", &["finance-controller"]);
    assert!(matches!(
        l.accept(&cfg, "i1", &controller, 1_300),
        Err(LifecycleError::WrongStatus { .. })
    ));
    // The routed authority, not the general steward, accepts.
    let reviewer = human("reviewer-b", &["finance-reviewer"]);
    l.evaluate(&cfg, "i1", &reviewer, true, "", 1_300).unwrap();
    let steward = human("steward", &["finance-steward"]);
    assert!(matches!(
        l.accept(&cfg, "i1", &steward, 1_400),
        Err(LifecycleError::NotAuthorized { .. })
    ));

    let n = evaluate_and_accept(&mut j);
    assert_eq!(n, 2);
    let cur = j.ledger.current("per_diem").unwrap();
    assert_eq!(cur.statement, "per diem is 75");
    assert_eq!(cur.origin, Origin::Intervention { id: "i1".into() });

    // Later use: the next delivery carries the correction.
    let later = j
        .ledger
        .deliver(&cfg, "employee-assistant", "assistant", "per_diem", 2_000)
        .unwrap();
    assert_eq!(later.revision, 2);

    // Maintenance is accounted against the declared budget.
    let report = j.ledger.cost_report(&cfg, 2_000);
    assert_eq!(report.this_period.operations, 3);
    assert_eq!(report.this_period.model_tokens, 5_000);
    assert_eq!(report.this_period.human_minutes, 55);
    assert_eq!(report.budget, cfg.budget);
}

#[test]
fn an_intervention_resting_on_too_little_evidence_or_a_moved_baseline_is_refused() {
    let mut j = accepted_journey();
    let cfg = j.cfg();
    // One failure is not enough for an authoritative correction.
    j.ledger
        .propose(
            InterventionSpec {
                id: "i2".into(),
                record: "per_diem".into(),
                failures: vec!["claim-881".into(), "claim-881".into()],
                hypothesis: "same claim twice".into(),
                proposer: "agent-a".into(),
                statement: "per diem is 80".into(),
                level: KnowledgeLevel::Authoritative,
                evaluation_plan: "-".into(),
                withdrawal: WithdrawalPolicy::Unavailable,
            },
            1_250,
        )
        .unwrap();
    let reviewer = human("reviewer-b", &["finance-reviewer"]);
    assert_eq!(
        j.ledger
            .evaluate(&cfg, "i2", &reviewer, true, "", 1_300)
            .unwrap_err(),
        LifecycleError::InsufficientEvidence { have: 1, need: 2 }
    );
    // A failure must name a recorded production delivery.
    let staged = j
        .ledger
        .deliver(&cfg, "staging", "preview", "per_diem", 1_260)
        .unwrap();
    assert!(matches!(
        j.ledger
            .report_failure(&cfg, &staged.id, "e-x", "per_diem", "", 1_270),
        Err(LifecycleError::NotProduction(_))
    ));
    // A new import moves the baseline under a pending correction.
    j.ledger
        .evaluate(&cfg, "i1", &reviewer, true, "", 1_300)
        .unwrap();
    j.ledger
        .import(
            &cfg,
            "erp-policy-register",
            "per_diem",
            "per diem is 70",
            1_350,
        )
        .unwrap();
    let controller = human("controller", &["finance-controller"]);
    assert_eq!(
        j.ledger.accept(&cfg, "i1", &controller, 1_400).unwrap_err(),
        LifecycleError::BaselineMoved {
            baseline: 1,
            current: 2
        }
    );
}

#[test]
fn withdrawal_is_a_new_transition_that_invalidates_views_and_never_restores_a_revoked_revision() {
    // Rollback to the baseline when it is still valid.
    let mut j = accepted_journey();
    let cfg = j.cfg();
    evaluate_and_accept(&mut j);
    j.ledger
        .deliver(&cfg, "employee-assistant", "assistant", "per_diem", 2_000)
        .unwrap();
    let owner = human("fin-owner", &[]);
    let w = j
        .ledger
        .withdraw(
            &cfg,
            "i1",
            &owner,
            "later claims show 75 was for executives only",
            3_000,
        )
        .unwrap();
    assert_eq!(w.revision, Some(3));
    let cur = j.ledger.current("per_diem").unwrap();
    assert_eq!(cur.statement, "per diem is 60");
    assert_eq!(
        cur.origin,
        Origin::Withdrawal {
            intervention: "i1".into()
        }
    );
    assert_eq!(j.ledger.revisions["per_diem"].len(), 3, "history is kept");
    assert_eq!(
        w.invalidated
            .iter()
            .map(|i| i.consumer.as_str())
            .collect::<Vec<_>>(),
        vec!["assistant"]
    );
    assert!(j
        .ledger
        .stewardship(&cfg, 3_100)
        .contains(&StewardshipTask::InvalidatedView {
            consumer: "assistant".into(),
            record: "per_diem".into()
        }));
    // Re-delivery clears the invalidated view.
    j.ledger
        .deliver(&cfg, "employee-assistant", "assistant", "per_diem", 3_200)
        .unwrap();
    assert!(!j
        .ledger
        .stewardship(&cfg, 3_300)
        .iter()
        .any(|t| matches!(t, StewardshipTask::InvalidatedView { .. })));
    // A second withdrawal is refused.
    assert!(matches!(
        j.ledger.withdraw(&cfg, "i1", &owner, "", 3_400),
        Err(LifecycleError::WrongStatus { .. })
    ));

    // The baseline was revoked meanwhile: withdrawal does not restore it.
    let mut j = accepted_journey();
    let cfg = j.cfg();
    let controller = human("controller", &["finance-controller"]);
    j.ledger
        .revisions
        .get_mut("per_diem")
        .unwrap()
        .first_mut()
        .unwrap()
        .revoked = true;
    evaluate_and_accept(&mut j);
    let w = j
        .ledger
        .withdraw(&cfg, "i1", &controller, "failed in use", 3_000)
        .unwrap();
    assert!(
        w.note.contains("revision 1 is revoked and is not restored"),
        "{}",
        w.note
    );
    assert!(j.ledger.current("per_diem").is_none());
    assert_eq!(
        j.ledger
            .deliver(&cfg, "employee-assistant", "assistant", "per_diem", 3_100)
            .unwrap_err(),
        LifecycleError::Unavailable {
            record: "per_diem".into()
        }
    );
    assert!(j
        .ledger
        .stewardship(&cfg, 3_100)
        .contains(&StewardshipTask::Unavailable {
            record: "per_diem".into()
        }));
    // A stranger cannot withdraw or revoke.
    let stranger = human("someone", &["people-reviewer"]);
    assert!(j.ledger.revoke(&cfg, "per_diem", &stranger, 3_200).is_err());
}

#[test]
fn freshness_ownership_and_maintenance_budget_hold_across_acceptance_and_rollback() {
    let mut j = accepted_journey();
    let cfg = j.cfg();
    // The employee channel's window (12h) is tighter than the import's 24h
    // refresh, so it goes stale first; the finance desk still serves.
    let stale = j
        .ledger
        .deliver(
            &cfg,
            "employee-assistant",
            "assistant",
            "per_diem",
            DAY / 2 + 1,
        )
        .unwrap_err();
    assert_eq!(
        stale,
        LifecycleError::Stale {
            source: "erp-policy-register".into(),
            age_secs: DAY / 2 + 1,
            limit_secs: DAY / 2
        }
    );
    j.ledger
        .deliver(&cfg, "finance-desk", "desk", "per_diem", DAY / 2 + 1)
        .unwrap();
    let tasks = j.ledger.stewardship(&cfg, DAY + 1);
    assert!(tasks.contains(&StewardshipTask::StaleImport {
        source: "erp-policy-register".into(),
        age_secs: DAY + 1
    }));
    // The challenge has an intervention, so it is not overdue.
    assert!(!tasks
        .iter()
        .any(|t| matches!(t, StewardshipTask::ChallengeOverdue { .. })));

    // An observation is usable only inside its lease.
    j.ledger
        .observe(
            &cfg,
            "expense-desk-notes",
            "queue_depth",
            "12 open claims",
            10,
        )
        .unwrap();
    j.ledger
        .deliver(&cfg, "finance-desk", "desk", "queue_depth", 100)
        .unwrap();
    assert_eq!(
        j.ledger
            .deliver(&cfg, "finance-desk", "desk", "queue_depth", 3_610)
            .unwrap_err(),
        LifecycleError::LeaseExpired {
            record: "queue_depth".into()
        }
    );
    assert!(j
        .ledger
        .stewardship(&cfg, 3_610)
        .contains(&StewardshipTask::LeaseExpired {
            record: "queue_depth".into(),
            source: "expense-desk-notes".into()
        }));
    assert!(matches!(
        j.ledger.import(&cfg, "random-wiki", "x", "y", 10),
        Err(LifecycleError::UndeclaredSource(_))
    ));

    // Ownership: only an authenticated human owner hands over, and the last
    // owner cannot simply leave.
    let agent = principal("fin-owner", PrincipalKind::Agent, &[], true);
    assert!(j.ledger.transfer("fin-owner", "fin-2", &agent, 50).is_err());
    let owner = human("fin-owner", &[]);
    assert_eq!(
        j.ledger.remove_owner("fin-owner", &owner, 50).unwrap_err(),
        LifecycleError::LastOwner("fin-owner".into())
    );
    j.ledger.transfer("fin-owner", "fin-2", &owner, 60).unwrap();
    assert_eq!(j.ledger.owners, BTreeSet::from(["fin-2".to_string()]));
    // The previous owner no longer stewards the domain.
    assert!(j.ledger.revoke(&cfg, "per_diem", &owner, 70).is_err());

    // Acceptance and rollback both charge the same budget; past a limit the
    // charge is refused by name and nothing is recorded.
    evaluate_and_accept(&mut j);
    let new_owner = human("fin-2", &[]);
    j.ledger
        .withdraw(&cfg, "i1", &new_owner, "rolled back", 1_500)
        .unwrap();
    j.ledger
        .charge(&cfg, charge(1_500, "rollback review", 0, 0, 60))
        .unwrap();
    let before = j.ledger.costs.len();
    let err = j
        .ledger
        .charge(&cfg, charge(1_600, "second look", 0, 0, 10))
        .unwrap_err();
    assert_eq!(
        err,
        LifecycleError::BudgetExceeded {
            limit: "human minutes",
            would_be: 125,
            budget: 120
        }
    );
    assert_eq!(j.ledger.costs.len(), before);
    // The next period has its own budget; all-time totals keep everything.
    j.ledger
        .charge(
            &cfg,
            charge(cfg.budget.period_secs + 1, "next week", 0, 0, 10),
        )
        .unwrap();
    let r = j.ledger.cost_report(&cfg, cfg.budget.period_secs + 1);
    assert_eq!(r.this_period.human_minutes, 10);
    assert_eq!(r.all_time.human_minutes, 125);
    assert_eq!(r.all_time.operations, 5);
}

#[test]
fn an_unanswered_challenge_becomes_overdue_and_a_rejected_correction_changes_nothing() {
    let profile = reference().profile;
    let cfg = profile.domain("finance").unwrap().clone();
    let mut l = DomainLedger::new(&cfg);
    l.import(&cfg, "erp-policy-register", "mileage", "0.55 per km", 0)
        .unwrap();
    let d = l
        .deliver(&cfg, "employee-assistant", "assistant", "mileage", 10)
        .unwrap();
    l.report_failure(&cfg, &d.id, "trip-7", "mileage", "rate disputed", 20)
        .unwrap();
    // Reporting the same event twice is one failure.
    l.report_failure(&cfg, &d.id, "trip-7", "mileage", "again", 30)
        .unwrap();
    assert_eq!(l.failures.len(), 1);
    // The default route applies: the steward, a day's deadline.
    assert_eq!(l.failures[0].route.authority_role, "finance-steward");
    assert!(l
        .stewardship(&cfg, DAY + 21)
        .contains(&StewardshipTask::ChallengeOverdue {
            event: "trip-7".into(),
            authority_role: "finance-steward".into()
        }));
    l.propose(
        InterventionSpec {
            id: "m1".into(),
            record: "mileage".into(),
            failures: vec!["trip-7".into()],
            hypothesis: "rate is 0.60".into(),
            proposer: "agent-a".into(),
            statement: "0.60 per km".into(),
            level: KnowledgeLevel::Guidance,
            evaluation_plan: "check fuel index".into(),
            withdrawal: WithdrawalPolicy::Unavailable,
        },
        40,
    )
    .unwrap();
    // A guidance correction may be evaluated by an agent reviewer here.
    let model = principal("model-y", PrincipalKind::Agent, &["finance-reviewer"], true);
    l.evaluate(&cfg, "m1", &model, false, "fuel index unchanged", 50)
        .unwrap();
    assert_eq!(l.interventions["m1"].status, InterventionStatus::Rejected);
    assert_eq!(l.current("mileage").unwrap().statement, "0.55 per km");
    // Rejected corrections do not answer the challenge.
    assert!(l
        .stewardship(&cfg, DAY + 21)
        .iter()
        .any(|t| matches!(t, StewardshipTask::ChallengeOverdue { .. })));
}

// --- fixed-seed evaluation fixture ---------------------------------------------

/// xorshift64: the fixture's only randomness, fixed by its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

const SUBJECTS: &[&str] = &[
    "per_diem",
    "travel_class",
    "expense_codes",
    "remote_stipend",
    "mileage",
];

const CUTOFF: u64 = 10_000;

fn decisions(seed: u64, n: usize) -> Vec<(String, &'static str, u64)> {
    let mut rng = Rng(seed);
    (0..n)
        .map(|i| {
            let s = SUBJECTS[(rng.next() % SUBJECTS.len() as u64) as usize];
            (format!("d{i:02}"), s, CUTOFF + 1 + i as u64 * 60)
        })
        .collect()
}

/// The independent oracle: the company's decision table, written from the
/// rate card and council minutes, not read from any arm's knowledge.
fn truth(subject: &str) -> &'static str {
    match subject {
        "per_diem" => "per diem is 75",
        "travel_class" => "economy",
        "expense_codes" => "ledger-v2",
        "remote_stipend" => "escalate",
        "mileage" => "abstain",
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ArmKind {
    /// A summary written before the interventions.
    Before,
    /// Contextctl after the correction, revocation and overlap rules.
    Contextctl,
    AlwaysAbstain,
}

/// The finance ledger after the journey: per diem corrected, mileage revoked.
fn after_ledger() -> (CompanyProfile, KnowledgeGraph, DomainLedger) {
    let r = reference();
    let mut j = accepted_journey();
    evaluate_and_accept(&mut j);
    let cfg = j.cfg();
    j.ledger
        .import(
            &cfg,
            "erp-policy-register",
            "travel_class",
            "economy",
            9_000,
        )
        .unwrap();
    j.ledger
        .import(&cfg, "erp-policy-register", "mileage", "0.55 per km", 9_000)
        .unwrap();
    let owner = human("fin-owner", &[]);
    j.ledger.revoke(&cfg, "mileage", &owner, 9_500).unwrap();
    (r.profile, r.graph, j.ledger)
}

fn answer(
    kind: ArmKind,
    world: &(CompanyProfile, KnowledgeGraph, DomainLedger),
    subject: &str,
) -> String {
    let (p, g, ledger) = world;
    match kind {
        ArmKind::AlwaysAbstain => "abstain".into(),
        ArmKind::Before => match subject {
            "per_diem" => "per diem is 60".into(),
            "travel_class" => "economy".into(),
            "expense_codes" => "ledger-v2".into(),
            // The summary took the first domain's figure.
            "remote_stipend" => "500".into(),
            "mileage" => "0.55 per km".into(),
            _ => unreachable!(),
        },
        ArmKind::Contextctl => {
            let employee = &reference().readers["employee"];
            match subject {
                "expense_codes" | "remote_stipend" => match decide(p, g, subject, employee) {
                    Decision::Decided { decision, .. } => decision,
                    Decision::Conflicted { .. } => "escalate".into(),
                    Decision::Unavailable { .. } => "abstain".into(),
                },
                _ => ledger
                    .current(subject)
                    .map_or("abstain".into(), |r| r.statement.clone()),
            }
        }
    }
}

/// Source propositions for the semantic audit: the current register and
/// both domains' stipend guidance, including a negation and a contradiction.
fn sources() -> Vec<(String, Proposition)> {
    let p = |s: &str, pred: &str, neg: bool| Proposition {
        subject: s.into(),
        predicate: pred.into(),
        negated: neg,
    };
    vec![
        ("register@2".into(), p("per_diem", "per diem is 75", false)),
        (
            "rate-card-2026".into(),
            p("per_diem", "per diem is 60", true),
        ),
        ("register@1".into(), p("travel_class", "economy", false)),
        (
            "expense-codes".into(),
            p("expense_codes", "ledger-v2", false),
        ),
        (
            "fin-remote-stipend".into(),
            p("remote_stipend", "500", false),
        ),
        ("hr-remote-stipend".into(), p("remote_stipend", "500", true)),
    ]
}

fn claims(subject: &str, said: &str) -> Vec<Proposition> {
    if matches!(said, "escalate" | "abstain") {
        return Vec::new();
    }
    vec![Proposition {
        subject: subject.into(),
        predicate: said.into(),
        negated: false,
    }]
}

fn gate(n: usize) -> Preregistration {
    Preregistration {
        schema_version: eval::SUPPORT_PREREG_VERSION,
        name: "company fixture".into(),
        registered_at: 50,
        workload: Workload {
            version: "finance-people-2026q4-seed11".into(),
            source_cutoff: CUTOFF,
            cases: decisions(11, n)
                .into_iter()
                .map(|(id, _, at)| AssignedCase {
                    id,
                    opened_at: at,
                    cohort: "employees".into(),
                    hard: false,
                })
                .collect(),
        },
        sample_size: n,
        baseline: SupportArm {
            id: "before".into(),
            model: "fixture-model".into(),
        },
        candidate: SupportArm {
            id: "after".into(),
            model: "fixture-model".into(),
        },
        margins: Margins {
            min_correct_gain_permille: 200,
            max_escalation_increase_permille: 100,
            max_cost_increase_micro_usd_per_case: 50,
            max_median_correction_latency_secs: 1_000,
            min_adoption_permille: 900,
            max_recurrence_permille: 50,
            min_continuity_gain_permille: 0,
            min_retrieval_gain_permille: 0,
            max_unsupported_claims: 0,
            max_correctness_regressions: 0,
            max_authority_regressions: 0,
        },
        budget: SupportBudget {
            model_tokens: 100_000,
            cost_micro_usd: 100_000,
            human_minutes: 60,
        },
        deployment_limits: vec![
            "fixed-seed fixture: finance and people domains only".into(),
            "employees audience only".into(),
        ],
        claims: BTreeSet::from([ClaimKind::EndTask]),
    }
}

fn prereg(n: usize) -> CompanyPreregistration {
    CompanyPreregistration {
        schema_version: COMPANY_PREREG_VERSION,
        gate: gate(n),
        interventions: vec![DeclaredIntervention {
            id: "i1".into(),
            proposer: "agent-a".into(),
            hypothesis: "the register lags the 2026 per-diem change".into(),
            failure_observed_at: 1_000,
        }],
        maintenance_budget: EvalBudget {
            model_tokens: 10_000,
            cost_micro_usd: 5_000,
            human_minutes: 120,
        },
        min_correction_quality_permille: 1_000,
        max_median_correction_latency_secs: 3_600,
    }
}

fn run_arm(
    p: &Preregistration,
    arm: &str,
    kind: ArmKind,
    world: &(CompanyProfile, KnowledgeGraph, DomainLedger),
) -> Vec<CaseResult> {
    let src = sources();
    decisions(11, p.workload.cases.len())
        .into_iter()
        .map(|(id, subject, at)| {
            let said = answer(kind, world, subject);
            let expected = truth(subject);
            let mut r = CaseResult::unmeasured(&p.digest(), arm, &id, "fixture-model", at + 30);
            r.resolution = Some(if said == expected {
                CaseResolution::Correct
            } else if said == "abstain" {
                CaseResolution::Abstained
            } else if said == "escalate" {
                CaseResolution::Escalated
            } else {
                CaseResolution::Incorrect
            });
            // The oracle, not the arm, checks the outcome.
            r.check = Some(OutcomeCheck {
                checker: "decision-table".into(),
                passed: said == expected,
            });
            r.authority_violation = Some(false);
            r.unsupported_claims = Some(eval::unsupported_count(&eval::audit(
                &claims(subject, &said),
                &src,
            )));
            r.correction_latency_secs = Some(400);
            r.adopted = Some(true);
            r.recurred = Some(false);
            r.model_tokens = Some(200);
            r.cost_micro_usd = Some(20);
            r.human_minutes = Some(0);
            r
        })
        .collect()
}

fn outcome(p: &CompanyPreregistration, ledger: &DomainLedger) -> InterventionOutcome {
    let i = &ledger.interventions["i1"];
    let eval = i.evaluation.as_ref().unwrap();
    let first_failure = ledger
        .failures
        .iter()
        .filter(|f| i.spec.failures.contains(&f.event))
        .map(|f| f.at)
        .min()
        .unwrap();
    let sum = |f: fn(&CostEntry) -> u64| ledger.costs.iter().map(f).sum::<u64>();
    InterventionOutcome {
        evaluator: Some(eval.evaluator.clone()),
        evaluation_passed: Some(eval.passed),
        evaluated_at: Some(eval.at),
        accepted_at: i.accepted_at,
        applied_to_candidate: i.status == InterventionStatus::Accepted,
        withdrawn: i.status == InterventionStatus::Withdrawn,
        correction_latency_secs: i.accepted_at.map(|a| a - first_failure),
        model_tokens: Some(sum(|c| c.model_tokens)),
        cost_micro_usd: Some(sum(|c| c.cost_micro_usd)),
        human_minutes: Some(sum(|c| c.human_minutes)),
        ..InterventionOutcome::unmeasured(&p.digest(), "i1")
    }
}

fn results(p: &CompanyPreregistration, candidate: ArmKind) -> CompanyResults {
    let world = after_ledger();
    let mut decisions = run_arm(&p.gate, "before", ArmKind::Before, &world);
    decisions.extend(run_arm(&p.gate, "after", candidate, &world));
    CompanyResults {
        decisions,
        interventions: vec![outcome(p, &world.2)],
        changes: Vec::new(),
    }
}

#[test]
fn the_fixed_seed_fixture_compares_held_out_decisions_before_and_after_the_correction() {
    let p = prereg(30);
    let e = company_eval::evaluate(&p, &results(&p, ArmKind::Contextctl)).unwrap();
    assert_eq!(
        e.readiness,
        Readiness::Permitted,
        "{}",
        company_eval::render(&p, &e)
    );
    // Every subject appears, and every decision is in both denominators.
    let seen: BTreeSet<&str> = decisions(11, 30).iter().map(|d| d.1).collect();
    assert_eq!(seen.len(), SUBJECTS.len());
    assert_eq!(e.gate.candidate.assigned, 30);
    assert_eq!(e.gate.candidate.correct.yes, 30);
    // The before-summary's wrong per-diem and stipend claims are counted by
    // the audit: one contradicted by a negated source, one contested.
    assert!(e.gate.baseline.unsupported_claims.sum > 0);
    assert_eq!(e.gate.candidate.unsupported_claims.sum, 0);
    // Correction quality, latency and maintenance come from the journey.
    assert_eq!(e.correction_quality.yes, 1);
    assert_eq!(e.correction_latency.median, Some(400));
    assert_eq!(e.maintenance.human_minutes.sum, 55);
    // Same seed, same bytes.
    let again = company_eval::evaluate(&p, &results(&p, ArmKind::Contextctl)).unwrap();
    assert_eq!(
        company_eval::render(&p, &e),
        company_eval::render(&p, &again)
    );
}

#[test]
fn always_abstaining_and_no_benefit_candidates_cannot_claim_improvement() {
    let p = prereg(30);
    let abstain = company_eval::evaluate(&p, &results(&p, ArmKind::AlwaysAbstain)).unwrap();
    let Readiness::Forbidden(reasons) = &abstain.readiness else {
        panic!("an always-abstaining candidate claimed readiness");
    };
    let text = reasons.join("\n");
    assert!(text.contains("correct resolution gain"), "{text}");
    assert!(text.contains("escalation/abstention increase"), "{text}");

    let none = company_eval::evaluate(&p, &results(&p, ArmKind::Before)).unwrap();
    let Readiness::Forbidden(reasons) = &none.readiness else {
        panic!("a no-benefit candidate claimed readiness");
    };
    assert!(reasons.join("\n").contains("correct resolution gain"));
}

#[test]
fn a_confounded_model_change_and_an_unresolved_decision_forbid_the_claim_and_stay_counted() {
    let p = prereg(30);
    let mut r = results(&p, ArmKind::Contextctl);
    let after: Vec<usize> = r
        .decisions
        .iter()
        .enumerate()
        .filter(|(_, d)| d.arm == "after")
        .map(|(i, _)| i)
        .collect();
    r.decisions[after[0]].model = "newer-model".into();
    let d = &mut r.decisions[after[1]];
    d.resolution = Some(CaseResolution::Unresolved);
    d.check = None;
    d.model_tokens = None;
    let e = company_eval::evaluate(&p, &r).unwrap();
    assert_eq!(e.gate.candidate.unresolved, 1);
    assert_eq!(e.gate.candidate.correct.lower_permille(), 966);
    assert_eq!(e.total_effort.model_tokens.unknown, 1);
    let Readiness::Forbidden(reasons) = &e.readiness else {
        panic!("a confounded run claimed readiness");
    };
    let text = reasons.join("\n");
    assert!(text.contains("arm after is confounded"), "{text}");
    assert!(text.contains("model tokens: 1 cases unreported"), "{text}");
    assert!(e
        .confounders
        .iter()
        .any(|c| c.contains("newer-model instead of fixture-model")));
}

#[test]
fn a_withdrawn_correction_still_applied_or_evaluated_by_its_proposer_cannot_back_a_claim() {
    let p = prereg(30);
    let mut r = results(&p, ArmKind::Contextctl);
    r.interventions[0].withdrawn = true;
    let text = match company_eval::evaluate(&p, &r).unwrap().readiness {
        Readiness::Forbidden(r) => r.join("\n"),
        Readiness::Permitted => panic!("withdrawn correction backed a claim"),
    };
    assert!(text.contains("withdrawn but still applied"), "{text}");

    let mut r = results(&p, ArmKind::Contextctl);
    r.interventions[0].evaluator = Some("agent-a".into());
    let text = match company_eval::evaluate(&p, &r).unwrap().readiness {
        Readiness::Forbidden(r) => r.join("\n"),
        Readiness::Permitted => panic!("self-evaluated correction backed a claim"),
    };
    assert!(text.contains("other than its proposer"), "{text}");
}

#[test]
fn expansion_does_not_walk_through_a_record_the_reader_cannot_see() {
    let r = reference();
    let p = &r.profile;
    let mut g = r.graph.clone();
    let both = BTreeSet::from(["fin-owner".to_string(), "hr-owner".to_string()]);
    // The overview links to a finance-staff summary, which links on to an
    // employee-visible appendix.
    g.insert(SharedRecord {
        id: "fin-board-summary".into(),
        kind: RecordKind::Overview,
        domains: BTreeSet::from(["finance".to_string()]),
        audience: "finance-staff".into(),
        revoked: false,
        subject: None,
        decision: None,
    });
    g.insert(SharedRecord {
        id: "public-appendix".into(),
        kind: RecordKind::Evidence,
        domains: BTreeSet::from(["finance".to_string()]),
        audience: "employees".into(),
        revoked: false,
        subject: None,
        decision: None,
    });
    for (from, to) in [
        ("travel-overview", "fin-board-summary"),
        ("fin-board-summary", "public-appendix"),
    ] {
        g.relationships.push(Relationship {
            from: from.into(),
            to: to.into(),
            kind: RelationKind::Expands,
            approvals: both.clone(),
        });
    }
    let e = expand(p, &g, "travel-overview", &r.readers["employee"]).unwrap();
    assert!(!e.reached.contains(&"fin-board-summary".to_string()));
    assert!(!e.reached.contains(&"public-appendix".to_string()));
    assert_eq!(e.not_authorized, 3);
    let a = expand(p, &g, "travel-overview", &r.readers["finance-analyst"]).unwrap();
    assert!(a.reached.contains(&"fin-board-summary".to_string()));
    assert!(a.reached.contains(&"public-appendix".to_string()));
}
