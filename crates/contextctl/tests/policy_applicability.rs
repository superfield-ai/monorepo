//! `ctx-policy-applicability`: typed three-valued policy predicates over
//! authoritative attributes, separate operations, human approvals bound to
//! exact revisions, and conservative disclosure envelopes
//! (`docs/contextctl/architecture.md` §3.1, §10, §12.1).

use contextctl::schema::authority::*;
use contextctl::schema::*;
use serde_json::json;
use std::collections::BTreeSet;

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn policy_with(rules: serde_json::Value, resolution: Option<&str>) -> PolicyEnvelope {
    let mut doc = json!({"format_version": 1, "rules": rules});
    if let Some(r) = resolution {
        doc["conflict_resolution"] = json!(r);
    }
    PolicyEnvelope {
        schema_version: SchemaVersion::default(),
        policy_id: PolicyId::new("publication").unwrap(),
        policy_revision: RevisionId::new("p1").unwrap(),
        administrator_scope: "ctl".into(),
        rules: doc,
    }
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

fn agent(id: &str) -> Principal {
    Principal {
        id: id.into(),
        kind: PrincipalKind::Agent,
        roles: set(&["executor"]),
        entitlements: BTreeSet::new(),
        authenticated: true,
        session_id: Some(format!("session-{id}")),
    }
}

fn applicability(repo: Option<&str>, tier: Option<&str>) -> Applicability {
    Applicability {
        repository: repo.map(str::to_string),
        product_tier: tier.map(str::to_string),
        ..Applicability::default()
    }
}

const RULES: &str = r#"[
  {"id": "curators-publish", "effect": "allow", "mandatory": true,
   "operations": ["publish", "accept"],
   "when": {"op": "all", "of": [
      {"op": "in", "attr": "principal.roles", "values": ["curator"]},
      {"op": "eq", "attr": "principal.kind", "value": "human"},
      {"op": "eq", "attr": "applicability.product_tier", "value": "enterprise"}
   ]}},
  {"id": "agents-submit", "effect": "allow",
   "operations": ["submit"],
   "when": {"op": "eq", "attr": "principal.kind", "value": "agent"}},
  {"id": "no-publish-outside-window", "effect": "deny", "mandatory": true,
   "operations": ["publish"],
   "when": {"op": "not", "of": {"op": "at_or_after", "attr": "time.effective", "value": 1000}}},
  {"id": "admins", "effect": "allow", "mandatory": true,
   "operations": ["administer", "declassify"],
   "when": {"op": "in", "attr": "principal.roles", "values": ["admin"]}}
]"#;

fn compiled() -> CompiledPolicy {
    compile(
        &policy_with(serde_json::from_str(RULES).unwrap(), None),
        PredicateLimits::default(),
    )
    .unwrap()
}

#[test]
fn predicates_are_three_valued_and_a_missing_attribute_is_unknown_not_false() {
    let p = compiled();
    let curator = human("ann", &["curator"]);
    // Every required input present: allow.
    let attrs = Attributes::from_context(
        &curator,
        &applicability(Some("ctl"), Some("enterprise")),
        Some(5000),
        Some(5000),
    );
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Allow
    );
    // The tier is missing: the mandatory allow is unknown, so the decision is unknown, never yes.
    let attrs = Attributes::from_context(
        &curator,
        &applicability(Some("ctl"), None),
        Some(5000),
        Some(5000),
    );
    let d = decide(&p, Operation::Publish, &attrs);
    assert_eq!(d.outcome, Outcome::Unknown);
    assert_eq!(d.unknown_rules, vec!["curators-publish"]);
    assert!(!d.permits());
    // The effective time is missing: the time rule is unknown too.
    let attrs = Attributes::from_context(
        &curator,
        &applicability(Some("ctl"), Some("enterprise")),
        None,
        Some(5000),
    );
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Unknown
    );
    // A false condition is false: a non-curator is denied, not unknown.
    let reader = human("bob", &["reader"]);
    let attrs = Attributes::from_context(
        &reader,
        &applicability(Some("ctl"), Some("enterprise")),
        Some(5000),
        Some(5000),
    );
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Deny
    );
    // Three-valued logic: unknown AND false is false; unknown OR true is true.
    let pred_unknown = Predicate::Eq {
        attr: "applicability.environment".into(),
        value: AttributeValue::Text("prod".into()),
    };
    let pred_false = Predicate::Eq {
        attr: "principal.kind".into(),
        value: AttributeValue::Text("agent".into()),
    };
    let pred_true = Predicate::Eq {
        attr: "principal.kind".into(),
        value: AttributeValue::Text("human".into()),
    };
    assert_eq!(evaluate(&pred_unknown, &attrs), Tri::Unknown);
    assert_eq!(
        evaluate(
            &Predicate::All {
                of: vec![pred_unknown.clone(), pred_false.clone()]
            },
            &attrs
        ),
        Tri::False
    );
    assert_eq!(
        evaluate(
            &Predicate::Any {
                of: vec![pred_unknown.clone(), pred_true.clone()]
            },
            &attrs
        ),
        Tri::True
    );
    assert_eq!(
        evaluate(
            &Predicate::Any {
                of: vec![pred_unknown.clone(), pred_false]
            },
            &attrs
        ),
        Tri::Unknown
    );
    assert_eq!(
        evaluate(
            &Predicate::Not {
                of: Box::new(pred_unknown)
            },
            &attrs
        ),
        Tri::Unknown
    );
}

#[test]
fn conflicting_mandatory_rules_are_a_conflict_unless_the_policy_resolves_them() {
    let rules = json!([
        {"id": "allow-publish", "effect": "allow", "mandatory": true, "operations": ["publish"],
         "when": {"op": "eq", "attr": "principal.kind", "value": "human"}},
        {"id": "deny-publish", "effect": "deny", "mandatory": true, "operations": ["publish"],
         "when": {"op": "eq", "attr": "applicability.environment", "value": "prod"}}
    ]);
    let attrs = Attributes::from_context(
        &human("ann", &[]),
        &Applicability {
            environment: Some("prod".into()),
            ..Applicability::default()
        },
        Some(1),
        Some(1),
    );
    let p = compile(
        &policy_with(rules.clone(), None),
        PredicateLimits::default(),
    )
    .unwrap();
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Conflict
    );
    let p = compile(
        &policy_with(rules.clone(), Some("deny_wins")),
        PredicateLimits::default(),
    )
    .unwrap();
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Deny
    );
    let p = compile(
        &policy_with(rules, Some("allow_wins")),
        PredicateLimits::default(),
    )
    .unwrap();
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Allow
    );
}

#[test]
fn policies_are_versioned_bounded_typed_and_refuse_scripts_and_unknown_attributes() {
    let bad_version = policy_with(json!([]), None);
    let mut doc = bad_version.rules.clone();
    doc["format_version"] = json!(2);
    let e = compile(
        &PolicyEnvelope {
            rules: doc,
            ..bad_version.clone()
        },
        PredicateLimits::default(),
    )
    .unwrap_err();
    assert!(
        matches!(e, PolicyError::UnsupportedFormat { version: 2, .. }),
        "{e}"
    );
    let unknown_attr = json!([{"id": "r", "effect": "allow", "operations": ["submit"],
        "when": {"op": "eq", "attr": "request.note", "value": "x"}}]);
    let e = compile(&policy_with(unknown_attr, None), PredicateLimits::default()).unwrap_err();
    assert!(matches!(e, PolicyError::UnknownAttribute { .. }), "{e}");
    let mut script = policy_with(json!([]), None);
    script.rules["script"] = json!("return true");
    let e = compile(&script, PredicateLimits::default()).unwrap_err();
    assert!(matches!(e, PolicyError::NotAPredicate { .. }), "{e}");
    let malformed = json!([{"id": "r", "effect": "allow", "operations": ["submit"],
        "when": {"op": "regex", "attr": "principal.id", "value": ".*"}}]);
    assert!(matches!(
        compile(&policy_with(malformed, None), PredicateLimits::default()),
        Err(PolicyError::Malformed(_))
    ));
    // Bounded depth.
    let mut nested = json!({"op": "present", "attr": "principal.id"});
    for _ in 0..12 {
        nested = json!({"op": "not", "of": nested});
    }
    let deep = json!([{"id": "deep", "effect": "allow", "operations": ["submit"], "when": nested}]);
    let e = compile(&policy_with(deep, None), PredicateLimits::default()).unwrap_err();
    assert!(matches!(e, PolicyError::TooDeep { .. }), "{e}");
    let empty = json!([{"id": "e", "effect": "allow", "operations": ["submit"], "when": {"op": "all", "of": []}}]);
    assert!(matches!(
        compile(&policy_with(empty, None), PredicateLimits::default()),
        Err(PolicyError::EmptyComposition { .. })
    ));
    let no_ops = json!([{"id": "n", "effect": "allow", "operations": [], "when": {"op": "present", "attr": "principal.id"}}]);
    assert!(matches!(
        compile(&policy_with(no_ops, None), PredicateLimits::default()),
        Err(PolicyError::NoOperations(_))
    ));
    // Dependency attributes are addressable by name.
    let dep = json!([{"id": "d", "effect": "allow", "operations": ["submit"],
        "when": {"op": "eq", "attr": "applicability.dependency.tokio", "value": "1.40"}}]);
    assert!(compile(&policy_with(dep, None), PredicateLimits::default()).is_ok());
}

#[test]
fn operations_are_separate_permissions() {
    let p = compiled();
    let bot = agent("worker-7");
    let attrs = Attributes::from_context(
        &bot,
        &applicability(Some("ctl"), Some("enterprise")),
        Some(5000),
        Some(5000),
    );
    assert_eq!(
        decide(&p, Operation::Submit, &attrs).outcome,
        Outcome::Allow
    );
    for op in [
        Operation::Curate,
        Operation::Accept,
        Operation::Publish,
        Operation::Administer,
        Operation::Declassify,
    ] {
        assert_eq!(
            decide(&p, op, &attrs).outcome,
            Outcome::Deny,
            "{op:?} must not follow from submit"
        );
    }
    let admin = human("root", &["admin"]);
    let attrs = Attributes::from_context(
        &admin,
        &applicability(Some("ctl"), Some("enterprise")),
        Some(5000),
        Some(5000),
    );
    assert_eq!(
        decide(&p, Operation::Administer, &attrs).outcome,
        Outcome::Allow
    );
    assert_eq!(
        decide(&p, Operation::Declassify, &attrs).outcome,
        Outcome::Allow
    );
    assert_eq!(
        decide(&p, Operation::Publish, &attrs).outcome,
        Outcome::Deny,
        "administering is not publishing"
    );
}

#[test]
fn applicability_is_evaluated_at_the_snapshot_and_missing_attributes_do_not_apply() {
    let record = Applicability {
        repository: Some("ctl".into()),
        product_tier: Some("enterprise".into()),
        effective_from: Some(1000),
        effective_until: Some(2000),
        ..Applicability::default()
    };
    let who = human("ann", &[]);
    let at = |repo: Option<&str>, tier: Option<&str>, t: Option<u64>| {
        Attributes::from_context(&who, &applicability(repo, tier), t, t)
    };
    assert_eq!(
        applies(&record, &at(Some("ctl"), Some("enterprise"), Some(1500))),
        Tri::True
    );
    assert_eq!(
        applies(&record, &at(Some("ctl"), Some("enterprise"), Some(2500))),
        Tri::False,
        "outside the effective window"
    );
    assert_eq!(
        applies(&record, &at(Some("other"), Some("enterprise"), Some(1500))),
        Tri::False
    );
    assert_eq!(
        applies(&record, &at(Some("ctl"), None, Some(1500))),
        Tri::Unknown,
        "tier unknown: cannot apply"
    );
    assert_eq!(
        applies(&record, &at(Some("ctl"), Some("enterprise"), None)),
        Tri::Unknown,
        "no effective time: cannot apply"
    );
    assert_eq!(
        applies(&Applicability::default(), &at(None, None, None)),
        Tri::True,
        "no constraint applies everywhere"
    );
    // Publication time is a different clock from effective time.
    let attrs = Attributes::from_context(
        &who,
        &applicability(Some("ctl"), Some("enterprise")),
        Some(1500),
        Some(9999),
    );
    assert_eq!(
        attrs.get("time.publication"),
        Some(&AttributeValue::Int(9999))
    );
    assert_eq!(applies(&record, &attrs), Tri::True);
}

fn proposal(actor: &str, candidate: &Digest) -> ProposalEnvelope {
    ProposalEnvelope {
        schema_version: SchemaVersion::default(),
        proposal_id: ProposalId::new("prop-1").unwrap(),
        target: Scoped::new(
            NamespaceId::new("ctl").unwrap(),
            RecordId::new("doc").unwrap(),
        ),
        base_revisions: vec![],
        candidate_digest: candidate.clone(),
        evidence: vec![],
        required_approvals: set(&["curator"]),
        approvals: set(&["ann"]),
        status: ProposalStatus::Pending,
        reason: None,
        actor: Some(actor.into()),
    }
}

fn binding(approver: Principal, candidate: &Digest, policy: &CompiledPolicy) -> ApprovalBinding {
    ApprovalBinding {
        approver,
        proposal_id: ProposalId::new("prop-1").unwrap(),
        candidate_digest: candidate.clone(),
        policy_id: policy.policy_id.clone(),
        policy_revision: policy.policy_revision.clone(),
        approved_at: 5000,
    }
}

#[test]
fn a_human_approval_binds_an_authenticated_independent_approver_to_the_exact_candidate_and_policy()
{
    let p = compiled();
    let candidate = Digest::of(b"candidate v1");
    let prop = proposal("worker-7", &candidate);
    let ann = human("ann", &["curator"]);
    let app = applicability(Some("ctl"), Some("enterprise"));
    let ok = verify_approval(
        &binding(ann.clone(), &candidate, &p),
        &prop,
        &p,
        std::slice::from_ref(&ann),
        &app,
        5000,
    )
    .unwrap();
    assert!(ok.permits());

    // The proposal's own `approvals` list is imported metadata: it proves nothing.
    assert!(matches!(
        imported_approval("ann"),
        AuthorityError::ImportedApprovalIgnored { .. }
    ));
    let imported = Principal::imported("ann", PrincipalKind::Human);
    let e = verify_approval(
        &binding(imported, &candidate, &p),
        &prop,
        &p,
        std::slice::from_ref(&ann),
        &app,
        5000,
    )
    .unwrap_err();
    assert!(
        matches!(e, AuthorityError::ApproverNotAuthenticated { .. }),
        "{e}"
    );
    // A forged approver field whose session is not among the authenticated principals.
    let mut forged = ann.clone();
    forged.session_id = Some("session-stolen".into());
    let e = verify_approval(
        &binding(forged, &candidate, &p),
        &prop,
        &p,
        std::slice::from_ref(&ann),
        &app,
        5000,
    )
    .unwrap_err();
    assert!(
        matches!(e, AuthorityError::ApproverNotPresent { .. }),
        "{e}"
    );
    // An agent cannot be the human in a human-controlled transition.
    let mut bot = agent("worker-9");
    bot.roles = set(&["curator"]);
    let e = verify_approval(
        &binding(bot.clone(), &candidate, &p),
        &prop,
        &p,
        &[bot],
        &app,
        5000,
    )
    .unwrap_err();
    assert!(matches!(e, AuthorityError::ApproverNotHuman { .. }), "{e}");
    // The submitter cannot approve their own proposal.
    let self_prop = proposal("ann", &candidate);
    let e = verify_approval(
        &binding(ann.clone(), &candidate, &p),
        &self_prop,
        &p,
        std::slice::from_ref(&ann),
        &app,
        5000,
    )
    .unwrap_err();
    assert!(
        matches!(e, AuthorityError::ApproverIsSubmitter { .. }),
        "{e}"
    );
    // Exact candidate and exact policy revision.
    let other = Digest::of(b"candidate v2");
    let e = verify_approval(
        &binding(ann.clone(), &other, &p),
        &prop,
        &p,
        std::slice::from_ref(&ann),
        &app,
        5000,
    )
    .unwrap_err();
    assert!(matches!(e, AuthorityError::CandidateMismatch { .. }), "{e}");
    let mut stale = p.clone();
    stale.policy_revision = RevisionId::new("p0").unwrap();
    let e = verify_approval(
        &binding(ann.clone(), &candidate, &stale),
        &prop,
        &p,
        std::slice::from_ref(&ann),
        &app,
        5000,
    )
    .unwrap_err();
    assert!(matches!(e, AuthorityError::PolicyMismatch { .. }), "{e}");
    // A human without the role: present and authenticated, but not permitted.
    let bob = human("bob", &["reader"]);
    let e = verify_approval(
        &binding(bob.clone(), &candidate, &p),
        &prop,
        &p,
        &[bob],
        &app,
        5000,
    )
    .unwrap_err();
    assert!(
        matches!(
            e,
            AuthorityError::ApprovalNotPermitted {
                outcome: Outcome::Deny,
                ..
            }
        ),
        "{e}"
    );
    // Missing applicability input: unknown, which is not permission either.
    let e = verify_approval(
        &binding(ann.clone(), &candidate, &p),
        &prop,
        &p,
        &[ann],
        &applicability(Some("ctl"), None),
        5000,
    )
    .unwrap_err();
    assert!(
        matches!(
            e,
            AuthorityError::ApprovalNotPermitted {
                outcome: Outcome::Unknown,
                ..
            }
        ),
        "{e}"
    );
}

#[test]
fn disclosure_is_the_conservative_intersection_and_citations_cannot_widen_it() {
    let internal = Disclosure {
        audiences: set(&["staff", "partners"]),
        restricted_citations: vec![],
    };
    let restricted = Disclosure {
        audiences: set(&["staff"]),
        restricted_citations: vec![Scoped::new(
            NamespaceId::new("ctl").unwrap(),
            RevisionId::new("r9").unwrap(),
        )],
    };
    let envelope = disclosure_envelope(&[&internal, &restricted]);
    assert_eq!(envelope.audiences, set(&["staff"]));
    assert_eq!(envelope.restricted_citations.len(), 1);
    assert_eq!(envelope.inputs, 2);
    assert!(
        disclosure_envelope(&[]).audiences.is_empty(),
        "no inputs permit no audience"
    );
    // An output that cites only public evidence still inherits the envelope.
    let widened = Disclosure {
        audiences: set(&["staff", "partners", "public"]),
        restricted_citations: vec![],
    };
    let e = check_output_disclosure(&envelope, &widened, None).unwrap_err();
    assert!(matches!(e, AuthorityError::AudienceWidened { .. }), "{e}");
    let within = Disclosure {
        audiences: set(&["staff"]),
        restricted_citations: vec![],
    };
    assert_eq!(
        check_output_disclosure(&envelope, &within, None).unwrap(),
        set(&["staff"])
    );
    // Re-import keeps the narrow envelope: an imported copy of the restricted
    // input is still an input with the same disclosure.
    let reimported = restricted.clone();
    let env2 = disclosure_envelope(&[&internal, &reimported, &restricted]);
    assert_eq!(env2.audiences, set(&["staff"]));
}

#[test]
fn only_a_separately_decided_declassification_grant_adds_audiences() {
    let p = compiled();
    let envelope = disclosure_envelope(&[&Disclosure {
        audiences: set(&["staff"]),
        restricted_citations: vec![],
    }]);
    let output = Disclosure {
        audiences: set(&["staff", "partners"]),
        restricted_citations: vec![],
    };
    let app = applicability(Some("ctl"), Some("enterprise"));
    let admin_grant = DeclassificationGrant {
        by: human("root", &["admin"]),
        policy_id: p.policy_id.clone(),
        policy_revision: p.policy_revision.clone(),
        added_audiences: set(&["partners"]),
    };
    assert_eq!(
        check_output_disclosure(&envelope, &output, Some((&admin_grant, &p, &app, 5000))).unwrap(),
        set(&["partners", "staff"])
    );
    // A curator may publish but may not declassify.
    let curator_grant = DeclassificationGrant {
        by: human("ann", &["curator"]),
        ..admin_grant.clone()
    };
    let e = check_output_disclosure(&envelope, &output, Some((&curator_grant, &p, &app, 5000)))
        .unwrap_err();
    assert!(
        matches!(
            e,
            AuthorityError::DeclassificationNotPermitted {
                outcome: Outcome::Deny
            }
        ),
        "{e}"
    );
    // An imported, unauthenticated admin identity decides nothing either way
    // that widens: it is still evaluated as a principal, and the grant's
    // audiences never exceed what the policy allows that principal.
    let imported_admin = DeclassificationGrant {
        by: Principal::imported("root", PrincipalKind::Human),
        ..admin_grant.clone()
    };
    let e = check_output_disclosure(&envelope, &output, Some((&imported_admin, &p, &app, 5000)))
        .unwrap_err();
    assert!(
        matches!(e, AuthorityError::DeclassificationNotPermitted { .. }),
        "{e}"
    );
    // A grant under another policy revision is refused.
    let stale = DeclassificationGrant {
        policy_revision: RevisionId::new("p0").unwrap(),
        ..admin_grant
    };
    let e =
        check_output_disclosure(&envelope, &output, Some((&stale, &p, &app, 5000))).unwrap_err();
    assert!(matches!(e, AuthorityError::PolicyMismatch { .. }), "{e}");
}
