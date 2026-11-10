//! `ctx-domain-model`: the durable schema layer round-trips, digests
//! deterministically, and refuses by name what the architecture says it must
//! (`docs/contextctl/architecture.md` §3, §6, §12.1, §15).

use contextctl::schema::*;
use std::collections::BTreeSet;

fn ns() -> NamespaceId {
    NamespaceId::new("ctl").unwrap()
}

fn authority(class: &str) -> AuthorityClass {
    AuthorityClass {
        class: class.into(),
        permitted_operations: ["propose", "publish"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    }
}

fn record(id: &str, class: &str) -> RecordEnvelope {
    RecordEnvelope {
        schema_version: SchemaVersion::default(),
        record_id: RecordId::new(id).unwrap(),
        kind: "document".into(),
        record_schema: "doc/1".into(),
        authority_class: authority(class),
        containment: Containment {
            domains: ["feature-x".to_string()].into_iter().collect(),
        },
        disclosure: Disclosure::default(),
        head: None,
    }
}

fn revision(
    record: &str,
    id: &str,
    parents: &[&str],
    position: u64,
    class: &str,
) -> RevisionEnvelope {
    RevisionEnvelope {
        schema_version: SchemaVersion::default(),
        record_id: RecordId::new(record).unwrap(),
        revision_id: RevisionId::new(id).unwrap(),
        content_digest: Digest::of(id.as_bytes()),
        payload: PayloadRef::Retained { bytes: 12 },
        authority_class: authority(class),
        policy_refs: vec![PolicyId::new("default").unwrap()],
        applicability: Applicability {
            repository: Some("superfield/ctl".into()),
            ..Applicability::default()
        },
        disclosure: Disclosure::default(),
        containment: Containment::default(),
        derivation: Derivation {
            parents: parents
                .iter()
                .map(|p| RevisionId::new(*p).unwrap())
                .collect(),
            cites: Vec::new(),
            transformation: None,
        },
        provenance: Provenance {
            principal: Some("service".into()),
            producer: Some("test".into()),
            observed_at: Some(1_700_000_000),
            recorded_at: Some(1_700_000_001),
        },
        commit_position: position,
    }
}

/// The identity, envelope and digest contract: every envelope kind survives
/// a JSON round trip unchanged, and the canonical digest of a known envelope
/// is a fixed value — the golden below is what any build must produce.
#[test]
fn envelopes_round_trip_and_canonical_digests_are_golden() {
    let rev = revision("doc-1", "r1", &[], 1, "canonical");
    let json = serde_json::to_string(&rev).unwrap();
    let back: RevisionEnvelope = serde_json::from_str(&json).unwrap();
    assert_eq!(back, rev);

    let canonical = canonical_json(&rev).unwrap();
    // Key order on the wire does not matter: a permuted object canonicalizes
    // to the same bytes and the same digest.
    let permuted: serde_json::Value = serde_json::from_str(&json).unwrap();
    let mut shuffled = String::from("{");
    let obj = permuted.as_object().unwrap();
    let mut keys: Vec<&String> = obj.keys().collect();
    keys.reverse();
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            shuffled.push(',');
        }
        shuffled.push_str(&format!(
            "{}:{}",
            serde_json::to_string(k).unwrap(),
            obj[*k]
        ));
    }
    shuffled.push('}');
    let reparsed: RevisionEnvelope = serde_json::from_str(&shuffled).unwrap();
    assert_eq!(canonical_json(&reparsed).unwrap(), canonical);
    assert_eq!(
        canonical_digest(&reparsed).unwrap(),
        canonical_digest(&rev).unwrap()
    );
    assert_eq!(
        canonical_digest(&rev).unwrap(),
        GOLDEN_REVISION_DIGEST,
        "canonical bytes changed:\n{canonical}"
    );

    let channel = ChannelEnvelope {
        schema_version: SchemaVersion::default(),
        channel_id: ChannelId::new("feature-x-handoff").unwrap(),
        channel_revision: RevisionId::new("c1").unwrap(),
        selector: Some("domain:feature-x".into()),
        template: Some(Scoped::new(ns(), TemplateId::new("handoff").unwrap())),
        required_content: vec![Scoped::new(ns(), RecordId::new("doc-1").unwrap())],
        delivery_policy: "stale-permitted".into(),
        publications: vec![RevisionId::new("p1").unwrap()],
    };
    let delivery = DeliveryEnvelope {
        schema_version: SchemaVersion::default(),
        delivery_id: DeliveryId::new("d1").unwrap(),
        channel_id: channel.channel_id.clone(),
        channel_revision: channel.channel_revision.clone(),
        projection_revision: RevisionId::new("p1").unwrap(),
        variant: DeliveryVariant {
            audience: ["agents".to_string()].into_iter().collect(),
            purpose: Some("continuation".into()),
            budget_tokens: Some(8000),
            ..DeliveryVariant::default()
        },
        snapshot_position: 7,
        content_digest: Digest::of(b"rendered"),
        manifest_digest: None,
        disclosure: Disclosure::default(),
    };
    let outcome = OutcomeReference {
        schema_version: SchemaVersion::default(),
        outcome_id: OutcomeId::new("o1").unwrap(),
        delivery_id: delivery.delivery_id.clone(),
        external_action: Some("merged feature-x".into()),
        observed_outcome: Some("no regressions".into()),
        proposed_change: None,
        evaluation: None,
    };
    for (name, value) in [
        ("channel", serde_json::to_value(&channel).unwrap()),
        ("delivery", serde_json::to_value(&delivery).unwrap()),
        ("outcome", serde_json::to_value(&outcome).unwrap()),
    ] {
        let text = serde_json::to_string(&value).unwrap();
        let again: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(again, value, "{name} must round-trip");
    }
    assert_eq!(
        canonical_digest(&delivery).unwrap(),
        GOLDEN_DELIVERY_DIGEST,
        "canonical bytes changed:\n{}",
        canonical_json(&delivery).unwrap()
    );
}

const GOLDEN_REVISION_DIGEST: &str =
    "fcb9ef55996e21a80888d8e42ff7b787aae514f415e25d0cbea3d9261dd0bc78";
const GOLDEN_DELIVERY_DIGEST: &str =
    "dcba1c15c36419cd046c8ceb93d13a15d15cb4db72b5fbb2ca0e36f341e2289c";

/// The five dimensions are separate fields, so one can change while the
/// others hold: a synthetic record can be secret and canonical content
/// public, and promotion touches authority alone.
#[test]
fn authority_confidentiality_applicability_containment_and_derivation_are_independent() {
    let mut rev = revision("doc-1", "r1", &[], 1, "synthetic");
    let before = rev.clone();
    rev.authority_class = authority("canonical");
    assert_eq!(rev.disclosure, before.disclosure);
    assert_eq!(rev.applicability, before.applicability);
    assert_eq!(rev.containment, before.containment);
    assert_eq!(rev.derivation, before.derivation);
    rev.disclosure.audiences.insert("operators".into());
    assert_eq!(rev.authority_class.class, "canonical");
    assert_eq!(
        rev.derivation, before.derivation,
        "disclosure never rewrites derivation"
    );
}

/// Canonical JSON has no floats: a value that smuggles one is refused by path.
#[test]
fn canonical_json_refuses_non_integer_numbers() {
    let value = serde_json::json!({"a": {"b": [1, 2.5]}});
    let err = canonical_json(&value).unwrap_err();
    assert_eq!(
        err,
        SchemaError::NonIntegerNumber {
            at: "$.a.b[1]".into()
        }
    );
    assert_eq!(
        canonical_json(&serde_json::json!({"z": 1, "a": [true, null, "x"]})).unwrap(),
        r#"{"a":[true,null,"x"],"z":1}"#
    );
}

#[test]
fn unknown_required_semantics_and_versions_are_refused_by_name() {
    let mut doc = NamespaceDocument::default();
    doc.schema_version.required_semantics = vec!["evidence-dag".into(), "quantum-merge".into()];
    assert_eq!(
        doc.validate().unwrap_err(),
        SchemaError::UnsupportedRequiredSemantics {
            required: vec!["quantum-merge".into()]
        }
    );
    doc.schema_version = SchemaVersion {
        version: 99,
        required_semantics: Vec::new(),
    };
    assert_eq!(
        doc.validate().unwrap_err(),
        SchemaError::UnsupportedSchemaVersion {
            version: 99,
            supported: SCHEMA_VERSION
        }
    );
    let ok = SchemaVersion {
        version: SCHEMA_VERSION,
        required_semantics: SUPPORTED_SEMANTICS.iter().map(|s| s.to_string()).collect(),
    };
    assert!(ok.check().is_ok());
}

#[test]
fn duplicate_identities_with_different_content_are_a_conflict() {
    let mut doc = NamespaceDocument {
        namespace: Some(ns()),
        records: vec![record("doc-1", "canonical"), record("doc-1", "canonical")],
        ..NamespaceDocument::default()
    };
    doc.validate()
        .expect("the same entity twice is not a conflict");
    doc.records[1].kind = "note".into();
    assert_eq!(
        doc.validate().unwrap_err(),
        SchemaError::DuplicateIdentity {
            kind: "record",
            id: "doc-1".into()
        }
    );
    // Two revisions with one id and different bytes.
    let mut doc = NamespaceDocument {
        namespace: Some(ns()),
        records: vec![record("doc-1", "canonical")],
        revisions: vec![
            revision("doc-1", "r1", &[], 1, "canonical"),
            revision("doc-1", "r1", &[], 2, "canonical"),
        ],
        ..NamespaceDocument::default()
    };
    assert!(matches!(
        doc.validate().unwrap_err(),
        SchemaError::DuplicateIdentity {
            kind: "revision",
            ..
        }
    ));
    doc.revisions.pop();
    doc.validate().unwrap();
}

/// Hostile identifiers — anything a store could read as a path — are refused
/// at the boundary, in deserialization as well as construction.
#[test]
fn traversal_and_hostile_identifiers_are_refused() {
    for bad in [
        "../x",
        "a/b",
        "a\\b",
        "C:x",
        "..",
        ".hidden",
        "",
        "with space",
        "ünïcode",
        "nul\0byte",
        &"x".repeat(129),
    ] {
        let err = RecordId::new(bad).unwrap_err();
        assert!(
            matches!(err, SchemaError::InvalidIdentifier { kind: "record", .. }),
            "{bad:?}: {err}"
        );
        let json = serde_json::to_string(bad).unwrap();
        assert!(
            serde_json::from_str::<RecordId>(&json).is_err(),
            "{bad:?} must be refused on the wire too"
        );
    }
    for good in ["doc-1", "feature_x.v2", "A", "0"] {
        RecordId::new(good).unwrap();
    }
    assert!(Digest::new("abc").is_err());
    assert!(Digest::new("G".repeat(64)).is_err());
    assert!(Digest::new("a".repeat(64)).is_ok());
}

/// `canonical C1 → summary S1 → proposal → canonical C2` is a finite history:
/// C2 cites C1 and S1, S1 cites C1, every edge points to the past. A graph
/// where an edge points forward, or returns to its start, is refused and the
/// refusal names the revisions.
#[test]
fn a_canonical_summary_proposal_canonical_history_is_valid_and_true_cycles_are_not() {
    let mut doc = NamespaceDocument {
        namespace: Some(ns()),
        records: vec![record("canon", "canonical"), record("summary", "synthetic")],
        revisions: vec![
            revision("canon", "c1", &[], 1, "canonical"),
            revision("summary", "s1", &["c1"], 2, "synthetic"),
            revision("canon", "c2", &["c1", "s1"], 4, "canonical"),
        ],
        proposals: vec![ProposalEnvelope {
            schema_version: SchemaVersion::default(),
            proposal_id: ProposalId::new("p1").unwrap(),
            target: Scoped::new(ns(), RecordId::new("canon").unwrap()),
            base_revisions: vec![RevisionId::new("c1").unwrap()],
            candidate_digest: Digest::of(b"c2"),
            evidence: vec![Scoped::new(ns(), RevisionId::new("s1").unwrap())],
            required_approvals: ["curator".to_string()].into_iter().collect(),
            approvals: ["curator".to_string()].into_iter().collect(),
            status: ProposalStatus::Accepted,
            reason: None,
            actor: Some("curator".into()),
        }],
        ..NamespaceDocument::default()
    };
    doc.validate()
        .expect("a C1 -> S1 -> proposal -> C2 history is finite evidence");

    // A forward reference: c1 claims s1 as a parent although s1 came later.
    let mut forward = doc.clone();
    forward.revisions[0].derivation.parents = vec![RevisionId::new("s1").unwrap()];
    assert_eq!(
        forward.validate().unwrap_err(),
        SchemaError::ForwardReference {
            revision: "c1".into(),
            parent: "s1".into()
        }
    );
    // A true cycle, with positions that would let it through the position check.
    let mut cycle = doc.clone();
    cycle.revisions[0].derivation.parents = vec![RevisionId::new("c2").unwrap()];
    cycle.revisions[0].commit_position = 4;
    cycle.revisions[1].commit_position = 4;
    cycle.revisions[2].commit_position = 4;
    let err = cycle.validate().unwrap_err();
    match err {
        SchemaError::RevisionCycle { through } => {
            assert!(through.first() == through.last(), "{through:?}")
        }
        SchemaError::ForwardReference { .. } => {}
        other => panic!("{other}"),
    }
    // A parent nobody published.
    let mut missing = doc.clone();
    missing.revisions[1].derivation.parents = vec![RevisionId::new("ghost").unwrap()];
    assert_eq!(
        missing.validate().unwrap_err(),
        SchemaError::MissingParent {
            revision: "s1".into(),
            parent: "ghost".into()
        }
    );
    // A revision of a record the document never defined.
    doc.records.remove(1);
    assert_eq!(
        doc.validate().unwrap_err(),
        SchemaError::MissingRecord {
            revision: "s1".into(),
            record: "summary".into()
        }
    );
}

/// The evidence DAG is not the dependency map and neither is the trigger
/// graph: a refresh loop is legal in the trigger graph only when bounded,
/// and never appears as evidence.
#[test]
fn live_dependencies_and_triggers_are_separate_from_evidence_and_trigger_cycles_need_limits() {
    let dag = EvidenceDag::from_revisions(&[revision("canon", "c1", &[], 1, "canonical")]);
    dag.validate().unwrap();

    let projection = Scoped::new(ns(), ProjectionId::new("dossier").unwrap());
    let head = DependencyTarget::Head {
        record: Scoped::new(ns(), RecordId::new("canon").unwrap()),
    };
    let deps = LiveDependencyMap {
        subscriptions: vec![Dependency {
            dependent: projection.clone(),
            on: head.clone(),
        }],
    };
    assert_eq!(deps.dependents_of(&head), vec![&projection]);
    assert!(deps
        .dependents_of(&DependencyTarget::Selector { name: "x".into() })
        .is_empty());

    let rule = |id: &str, on: &str, to: &str, limits: Option<TriggerLimits>| TriggerRule {
        rule_id: id.into(),
        on: on.into(),
        schedules: to.into(),
        limits,
    };
    let bounded = TriggerLimits {
        max_depth: 3,
        max_work: 10,
        max_retries: 1,
    };
    let unbounded = TriggerGraph {
        rules: vec![
            rule("a", "policy", "distill", None),
            rule("b", "distill", "policy", None),
        ],
    };
    match unbounded.validate().unwrap_err() {
        SchemaError::UnboundedTriggerCycle { through } => {
            assert_eq!(through.len(), 3, "{through:?}");
            assert_eq!(through.first(), through.last(), "{through:?}");
            let members: BTreeSet<&str> = through.iter().map(|s| s.as_str()).collect();
            assert_eq!(
                members,
                ["policy", "distill"].into_iter().collect(),
                "{through:?}"
            );
        }
        other => panic!("{other}"),
    }
    let limited = TriggerGraph {
        rules: vec![
            rule("a", "policy", "distill", Some(bounded.clone())),
            rule("b", "distill", "policy", Some(bounded)),
        ],
    };
    limited.validate().unwrap();
    let acyclic = TriggerGraph {
        rules: vec![
            rule("a", "policy", "distill", None),
            rule("b", "distill", "summary", None),
        ],
    };
    acyclic.validate().unwrap();
}

/// The runtime envelopes name a namespace, a snapshot and an operation and
/// carry no execution state — no status, lease, attempt or progress field.
#[test]
fn runtime_envelopes_carry_identity_and_pins_but_no_execution_state() {
    let snapshot = PinnedSnapshot {
        namespace: NamespaceRef {
            namespace: ns(),
            generation: 3,
        },
        commit_position: 42,
        state_digest: Digest::of(b"state@42"),
    };
    let op = OperationRef {
        namespace: snapshot.namespace.clone(),
        operation_id: OperationId::new("op-1").unwrap(),
        plan_revision: RevisionId::new("plan-7").unwrap(),
        input_snapshot: snapshot.clone(),
    };
    let json = serde_json::to_value(&op).unwrap();
    let keys: BTreeSet<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    assert_eq!(
        keys,
        [
            "input_snapshot",
            "namespace",
            "operation_id",
            "plan_revision"
        ]
        .into_iter()
        .collect()
    );
    for forbidden in [
        "status",
        "lease",
        "attempt",
        "progress",
        "state",
        "stdout",
        "exit_code",
    ] {
        assert!(
            !json.to_string().contains(&format!("\"{forbidden}\"")),
            "{forbidden} is the runtime's field, not the schema's"
        );
    }
    let back: OperationRef = serde_json::from_value(json).unwrap();
    assert_eq!(back, op);
    assert_eq!(
        canonical_digest(&snapshot).unwrap(),
        canonical_digest(&back.input_snapshot).unwrap()
    );
}
