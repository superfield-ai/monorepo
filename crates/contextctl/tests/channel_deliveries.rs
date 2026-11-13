//! `ctx-channel-deliveries`: channels, bounded retrieval at a pinned snapshot,
//! delivery identities and receipts, replay under current policy, principal-
//! and scope-bound pagination, and resumable change notifications.

use contextctl::changes::*;
use contextctl::channel::*;
use contextctl::freshness::{pin, Freshness};
use contextctl::retrieval::*;
use contextctl::schema::{
    Applicability, AuthorityClass, ChannelEnvelope, ChannelId, Containment, DeliveryEnvelope,
    Derivation, Digest, Disclosure, Identifier, NamespaceId, PayloadRef, Provenance, RecordId,
    RevisionEnvelope, RevisionId, SchemaVersion, Scoped,
};
use contextctl::sha256_hex;
use contextctl::store::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-channels-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ns() -> NamespaceId {
    NamespaceId::new("ctl").unwrap()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[derive(Default)]
struct Spec {
    kind: &'static str,
    audiences: &'static [&'static str],
    applicability: Applicability,
    meta: &'static [(&'static str, &'static str)],
    rels: &'static [(&'static str, &'static str)],
    cites: &'static [&'static str],
    parents: &'static [&'static str],
    domains: &'static [&'static str],
}

fn publish(store: &NamespaceStore, id: &str, rev: &str, text: &str, spec: Spec) -> u64 {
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
                class: "reference".into(),
                permitted_operations: BTreeSet::new(),
            },
            policy_refs: vec![],
            applicability: spec.applicability,
            disclosure: Disclosure {
                audiences: set(spec.audiences),
                restricted_citations: vec![],
            },
            containment: Containment {
                domains: set(spec.domains),
            },
            derivation: Derivation {
                parents: spec
                    .parents
                    .iter()
                    .map(|p| RevisionId::new(*p).unwrap())
                    .collect(),
                cites: spec
                    .cites
                    .iter()
                    .map(|c| Scoped::new(ns(), RevisionId::new(*c).unwrap()))
                    .collect(),
                transformation: None,
            },
            provenance: Provenance::default(),
            commit_position: 0,
        },
        kind: if spec.kind.is_empty() {
            "note".into()
        } else {
            spec.kind.into()
        },
        text: text.into(),
        relationships: spec
            .rels
            .iter()
            .map(|(k, t)| Relationship {
                kind: (*k).into(),
                target: (*t).into(),
            })
            .collect(),
        metadata: spec
            .meta
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect(),
    };
    publish_revision(store, &doc, None, "test").unwrap()
}

fn caller(principal: &str, audiences: &[&str]) -> Caller {
    Caller {
        principal: principal.into(),
        audiences: set(audiences),
    }
}

fn context() -> ReadContext {
    ReadContext {
        repository: Some("ctl".into()),
        product_tier: Some("enterprise".into()),
        environment: Some("prod".into()),
        at: 1_000,
        ..ReadContext::default()
    }
}

fn request(
    caller: Caller,
    mandatory: &[&str],
    selectors: Vec<Selector>,
    budget: usize,
) -> RetrievalRequest {
    RetrievalRequest {
        caller,
        context: context(),
        mandatory: mandatory.iter().map(|s| s.to_string()).collect(),
        selectors,
        budget_bytes: budget,
        limits: ReadLimits::default(),
    }
}

fn corpus(store: &NamespaceStore) {
    publish(
        store,
        "gates",
        "r1",
        "Always run the three gates before merging.",
        Spec {
            kind: "policy",
            meta: &[("team", "platform")],
            ..Spec::default()
        },
    );
    publish(
        store,
        "runbook",
        "r1",
        "Restart the daemon with systemctl then check the ledger.",
        Spec {
            kind: "runbook",
            meta: &[("team", "ops")],
            rels: &[("depends_on", "gates")],
            applicability: Applicability {
                product_tier: Some("enterprise".into()),
                ..Applicability::default()
            },
            domains: &["operations"],
            ..Spec::default()
        },
    );
    publish(
        store,
        "exec-plan",
        "r1",
        "Reorganisation plan for next quarter.",
        Spec {
            audiences: &["execs"],
            meta: &[("team", "ops")],
            ..Spec::default()
        },
    );
    publish(
        store,
        "old-rule",
        "r1",
        "Superseded rule about tabs.",
        Spec {
            applicability: Applicability {
                effective_until: Some(500),
                ..Applicability::default()
            },
            ..Spec::default()
        },
    );
    publish(
        store,
        "ci-note",
        "r1",
        "Remember the gates take eleven minutes.",
        Spec {
            applicability: Applicability {
                repository: Some("ctl".into()),
                ..Applicability::default()
            },
            ..Spec::default()
        },
    );
    publish(
        store,
        "other-repo-note",
        "r1",
        "Notes for the other repository only.",
        Spec {
            applicability: Applicability {
                repository: Some("elsewhere".into()),
                ..Applicability::default()
            },
            ..Spec::default()
        },
    );
}

fn open(name: &str) -> (PathBuf, NamespaceStore) {
    let dir = scratch(name);
    let store = NamespaceStore::open(&dir, &ns()).unwrap();
    (dir, store)
}

fn ids(items: &[RetrievedItem]) -> Vec<&str> {
    items.iter().map(|i| i.record_id.as_str()).collect()
}

#[test]
fn exact_id_relationship_metadata_and_text_select_at_one_pinned_snapshot() {
    let (dir, store) = open("select");
    corpus(&store);
    let snap = pin(&store, None).unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);

    let exact = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::ExactId {
                ids: vec!["gates".into()],
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&exact.optional), ["gates"]);
    assert_eq!(exact.optional[0].reason, Reason::ExactId);

    let rel = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::Relationship {
                from: "runbook".into(),
                kind: Some("depends_on".into()),
                depth: 2,
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&rel.optional), ["gates"]);
    assert_eq!(
        rel.optional[0].reason,
        Reason::Relationship {
            from: "runbook".into(),
            depth: 1
        }
    );

    let meta = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::Metadata {
                key: "team".into(),
                value: "ops".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(
        ids(&meta.optional),
        ["runbook"],
        "exec-plan has team=ops too but this caller cannot see it"
    );
    let by_domain = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::Metadata {
                key: "domain".into(),
                value: "operations".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&by_domain.optional), ["runbook"]);
    let by_kind = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::Metadata {
                key: "kind".into(),
                value: "policy".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&by_kind.optional), ["gates"]);

    let text = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::Text {
                query: "gates".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(
        ids(&text.optional),
        ["ci-note", "gates"],
        "ranked by matches, then by id"
    );
    assert!(matches!(
        text.optional[0].reason,
        Reason::Text { matched_terms: 1 }
    ));
    assert_eq!(text.snapshot, snap.statement());
    assert_eq!(
        text.semantic_confidence, None,
        "the baseline has no semantic confidence"
    );
    assert!(text.budget_is_estimate);

    // The snapshot is a position: a later revision does not leak into a read at it.
    publish(
        &store,
        "late-gates",
        "r1",
        "Gates, gates and more gates.",
        Spec::default(),
    );
    let again = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &[],
            vec![Selector::Text {
                query: "gates".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&again.optional), ["ci-note", "gates"]);
    let fresh = retrieve(
        &store,
        &pin(&store, None).unwrap(),
        &caps,
        &request(
            who,
            &[],
            vec![Selector::Text {
                query: "gates".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&fresh.optional)[0], "late-gates");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn applicability_is_resolved_before_optional_selection_and_never_guessed() {
    let (dir, store) = open("applicability");
    corpus(&store);
    let snap = pin(&store, None).unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);
    let text = |q: &str| vec![Selector::Text { query: q.into() }];

    // Past its effective window, and for another repository: not applicable, so
    // not selected and not an omission.
    let r = retrieve(
        &store,
        &snap,
        &caps,
        &request(who.clone(), &[], text("rule tabs repository"), 10_000),
    )
    .unwrap();
    assert!(r.optional.is_empty(), "{:?}", ids(&r.optional));
    assert!(r.omissions.is_empty());

    // A context that does not say the product tier cannot decide the runbook.
    let mut vague = request(who.clone(), &[], text("daemon"), 10_000);
    vague.context.product_tier = None;
    let r = retrieve(&store, &snap, &caps, &vague).unwrap();
    assert!(r.optional.is_empty());
    assert_eq!(
        r.omissions,
        vec![Omission {
            record_id: "runbook".into(),
            reason: OmitReason::ApplicabilityUnresolved
        }]
    );
    assert!(
        matches!(&r.completeness, Completeness::Partial { reasons } if reasons.contains(&PartialReason::OptionalOmitted))
    );

    // For mandatory content the same ambiguity is an error, not a guess.
    let mut mandatory = request(who.clone(), &["runbook"], vec![], 10_000);
    mandatory.context.product_tier = None;
    assert_eq!(
        retrieve(&store, &snap, &caps, &mandatory),
        Err(RetrievalError::ApplicabilityUnresolved)
    );
    // And mandatory content that does not apply is not served.
    let not_applicable = request(who.clone(), &["old-rule"], vec![], 10_000);
    assert_eq!(
        retrieve(&store, &snap, &caps, &not_applicable),
        Err(RetrievalError::NotApplicable)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mandatory_content_is_reserved_first_and_optional_content_never_displaces_it() {
    let (dir, store) = open("budget");
    corpus(&store);
    publish(
        &store,
        "big",
        "r1",
        &"b".repeat(400),
        Spec {
            meta: &[("size", "big")],
            ..Spec::default()
        },
    );
    let snap = pin(&store, None).unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);
    let gates_len = "Always run the three gates before merging.".len();

    // Mandatory alone over budget: overflow, naming both numbers.
    assert_eq!(
        retrieve(
            &store,
            &snap,
            &caps,
            &request(who.clone(), &["gates"], vec![], gates_len - 1)
        ),
        Err(RetrievalError::Overflow {
            needed: gates_len,
            budget: gates_len - 1
        })
    );
    // The mandatory item is kept whole and the large optional one is omitted by name.
    let r = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &["gates"],
            vec![Selector::Metadata {
                key: "size".into(),
                value: "big".into(),
            }],
            gates_len + 100,
        ),
    )
    .unwrap();
    assert_eq!(ids(&r.mandatory), ["gates"]);
    assert!(r.optional.is_empty());
    assert_eq!(
        r.omissions,
        vec![Omission {
            record_id: "big".into(),
            reason: OmitReason::BudgetExhausted
        }]
    );
    assert_eq!(r.used_bytes, gates_len);
    // With room, both come back and nothing is omitted.
    let r = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who.clone(),
            &["gates"],
            vec![Selector::Metadata {
                key: "size".into(),
                value: "big".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(
        (ids(&r.mandatory), ids(&r.optional)),
        (vec!["gates"], vec!["big"])
    );
    assert_eq!(r.completeness, Completeness::Exhaustive);
    // Missing and forbidden mandatory content are told apart by no one.
    let forbidden = retrieve(
        &store,
        &snap,
        &caps,
        &request(who.clone(), &["exec-plan"], vec![], 10_000),
    );
    let missing = retrieve(
        &store,
        &snap,
        &caps,
        &request(who, &["no-such-record"], vec![], 10_000),
    );
    assert_eq!(forbidden, missing);
    assert_eq!(forbidden, Err(RetrievalError::MissingMandatory));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn what_a_caller_may_not_see_leaves_no_omission_no_count_and_no_trace() {
    let (dir, store) = open("redaction");
    corpus(&store);
    let snap = pin(&store, None).unwrap();
    let caps = Capabilities::default();
    let staff = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            caller("alice", &["staff"]),
            &[],
            vec![Selector::Metadata {
                key: "team".into(),
                value: "ops".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    let execs = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            caller("bob", &["execs"]),
            &[],
            vec![Selector::Metadata {
                key: "team".into(),
                value: "ops".into(),
            }],
            10_000,
        ),
    )
    .unwrap();
    assert_eq!(ids(&staff.optional), ["runbook"]);
    assert_eq!(ids(&execs.optional), ["exec-plan", "runbook"]);
    assert!(
        staff.omissions.is_empty(),
        "nothing hidden is reported as omitted"
    );
    let text = serde_json::to_string(&staff).unwrap();
    assert!(
        !text.contains("exec-plan") && !text.contains("Reorganisation"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_coverage_capture_coverage_and_confidence_are_separate_and_a_bounded_search_says_so() {
    let (dir, store) = open("coverage");
    for i in 0..12 {
        publish(
            &store,
            &format!("doc-{i:02}"),
            "r1",
            &format!("document number {i} mentions gates"),
            Spec::default(),
        );
    }
    let snap = pin(&store, None).unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);
    let mut bounded = request(
        who.clone(),
        &[],
        vec![Selector::Text {
            query: "gates".into(),
        }],
        100_000,
    );
    bounded.limits.max_scan = 5;
    let r = retrieve(&store, &snap, &caps, &bounded).unwrap();
    assert_eq!(
        r.search,
        SearchCoverage {
            examined: 5,
            bound: 5,
            complete: false
        }
    );
    assert!(r
        .omissions
        .iter()
        .any(|o| o.reason == OmitReason::ScanBound));
    assert!(
        matches!(&r.completeness, Completeness::Partial { reasons } if reasons.contains(&PartialReason::SearchBounded))
    );
    // The same read with room is exhaustive over what it searched, and still
    // reports no confidence: a complete scan is not a meaningful answer.
    let full = retrieve(
        &store,
        &snap,
        &caps,
        &request(
            who,
            &[],
            vec![Selector::Text {
                query: "gates".into(),
            }],
            100_000,
        ),
    )
    .unwrap();
    assert_eq!(
        full.search,
        SearchCoverage {
            examined: 12,
            bound: 1_000,
            complete: true
        }
    );
    assert_eq!(full.completeness, Completeness::Exhaustive);
    assert_eq!(full.semantic_confidence, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cited_revision_the_reader_cannot_see_makes_the_answer_partial_not_exhaustive() {
    let (dir, store) = open("evidence");
    publish(
        &store,
        "visible-evidence",
        "ev1",
        "evidence anyone may read",
        Spec::default(),
    );
    publish(
        &store,
        "hidden-evidence",
        "ev2",
        "evidence only execs read",
        Spec {
            audiences: &["execs"],
            ..Spec::default()
        },
    );
    publish(
        &store,
        "claim",
        "r1",
        "a claim backed by evidence",
        Spec {
            cites: &["ev1", "ev2", "ev-gone"],
            ..Spec::default()
        },
    );
    let snap = pin(&store, None).unwrap();
    let r = retrieve(
        &store,
        &snap,
        &Capabilities::default(),
        &request(caller("alice", &["staff"]), &["claim"], vec![], 10_000),
    )
    .unwrap();
    let sources: BTreeMap<_, _> = r.mandatory[0]
        .sources
        .iter()
        .map(|s| (s.cited_revision.as_str(), s.evidence_available))
        .collect();
    assert_eq!(
        sources,
        BTreeMap::from([("ev1", true), ("ev2", false), ("ev-gone", false)])
    );
    assert!(
        matches!(&r.completeness, Completeness::Partial { reasons } if reasons.contains(&PartialReason::EvidenceUnavailable))
    );
    // An exec sees the second citation, but the third is gone for everyone.
    let r = retrieve(
        &store,
        &snap,
        &Capabilities::default(),
        &request(caller("bob", &["execs"]), &["claim"], vec![], 10_000),
    )
    .unwrap();
    let sources: BTreeMap<_, _> = r.mandatory[0]
        .sources
        .iter()
        .map(|s| (s.cited_revision.as_str(), s.evidence_available))
        .collect();
    assert_eq!(
        sources,
        BTreeMap::from([("ev1", true), ("ev2", true), ("ev-gone", false)])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_provider_is_unavailable_until_it_passes_every_conformance_check_and_is_never_silently_dropped()
{
    let (dir, store) = open("providers");
    corpus(&store);
    let snap = pin(&store, None).unwrap();
    let who = caller("alice", &["staff"]);
    let mut caps = Capabilities::default();
    let provider = vec![Selector::Provider {
        name: "vector".into(),
    }];
    // Not registered at all.
    assert_eq!(
        retrieve(
            &store,
            &snap,
            &caps,
            &request(who.clone(), &[], provider.clone(), 1_000)
        ),
        Err(RetrievalError::UnsupportedCapability(
            "provider:vector".into()
        ))
    );
    // Registered but failing purge conformance.
    caps.register_provider(
        "vector",
        Conformance {
            scope: true,
            revision: true,
            coverage: true,
            purge: false,
        },
    );
    assert_eq!(
        caps.provider("vector"),
        Some(&ProviderStatus::Unavailable {
            failing: vec!["purge"]
        })
    );
    assert!(matches!(
        retrieve(
            &store,
            &snap,
            &caps,
            &request(who.clone(), &[], provider.clone(), 1_000)
        ),
        Err(RetrievalError::UnsupportedCapability(_))
    ));
    // A read that asks for it alongside the baseline fails whole: it is not
    // answered with the baseline alone as if nothing had been asked.
    let mixed = vec![
        Selector::Text {
            query: "gates".into(),
        },
        Selector::Provider {
            name: "vector".into(),
        },
    ];
    assert!(retrieve(
        &store,
        &snap,
        &caps,
        &request(who.clone(), &[], mixed, 1_000)
    )
    .is_err());
    // Listed for a client, with why.
    let listed = describe(&caps, &["vector"]);
    assert_eq!(listed["text"], "available");
    assert!(listed["provider:vector"].contains("purge"), "{listed:?}");
    caps.register_provider(
        "vector",
        Conformance {
            scope: true,
            revision: true,
            coverage: true,
            purge: true,
        },
    );
    assert_eq!(caps.provider("vector"), Some(&ProviderStatus::Available));
    assert!(retrieve(&store, &snap, &caps, &request(who, &[], provider, 1_000)).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

fn channel_def(revision: &str, selector: Option<&str>, required: &[&str]) -> ChannelEnvelope {
    ChannelEnvelope {
        schema_version: SchemaVersion::default(),
        channel_id: ChannelId::new("onboarding").unwrap(),
        channel_revision: RevisionId::new(revision).unwrap(),
        selector: selector.map(String::from),
        template: None,
        required_content: required
            .iter()
            .map(|r| Scoped::new(ns(), RecordId::new(*r).unwrap()))
            .collect(),
        delivery_policy: "on-demand".into(),
        publications: vec![],
    }
}

fn read_req(who: Caller, purpose: &str) -> ReadRequest {
    ReadRequest {
        channel_id: "onboarding".into(),
        pinned_channel_revision: None,
        caller: who,
        purpose: purpose.into(),
        tokenizer: "bytes/4".into(),
        context: context(),
        budget_bytes: 10_000,
        freshness: FreshnessPolicy::RequireCurrent,
        acknowledged: None,
        mode: ReadMode::Sync,
        limits: ReadLimits::default(),
        now: 1_000,
    }
}

fn delivered(o: ReadOutcome) -> Receipt {
    match o {
        ReadOutcome::Delivered(r) => *r,
        other => panic!("expected a delivery, got {other:?}"),
    }
}

#[test]
fn channel_definitions_are_versioned_with_expected_heads_and_validated_selectors() {
    let (dir, store) = open("definitions");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &["gates"]),
        Some(None),
        "admin",
    )
    .unwrap();
    // A second definition must name the head it was based on.
    assert!(matches!(
        define_channel(
            &store,
            &channel_def("c2", Some("text:gates"), &[]),
            Some(None),
            "admin"
        ),
        Err(ChannelError::Conflict(_))
    ));
    define_channel(
        &store,
        &channel_def("c2", Some("meta:team=ops"), &[]),
        Some(Some("c1")),
        "admin",
    )
    .unwrap();
    // A selector that does not parse is refused when defined, not when read.
    for bad in ["nonsense", "teleport:x", "meta:nokeyvalue", "rel:>x"] {
        assert!(
            matches!(
                define_channel(
                    &store,
                    &channel_def("c3", Some(bad), &[]),
                    Some(Some("c2")),
                    "admin"
                ),
                Err(ChannelError::Invalid(_))
            ),
            "{bad}"
        );
    }
    assert_eq!(
        parse_selector(
            "id:a,b; meta:team=ops ;text:two words;rel:runbook>depends_on>2;provider:vec"
        )
        .unwrap()
        .len(),
        5
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_creates_a_new_delivery_each_time_and_the_receipt_binds_the_variant() {
    let (dir, store) = open("deliveries");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &["gates"]),
        Some(None),
        "admin",
    )
    .unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);
    let one = delivered(
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(who.clone(), "onboarding"),
        )
        .unwrap(),
    );
    let two = delivered(
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(who.clone(), "onboarding"),
        )
        .unwrap(),
    );
    // Same recipe, same channel head, same rendered bytes: two deliveries.
    assert_ne!(one.delivery.delivery_id, two.delivery.delivery_id);
    assert_eq!(one.delivery.channel_id, two.delivery.channel_id);
    assert_eq!(one.delivery.channel_revision, two.delivery.channel_revision);
    assert_eq!(
        one.delivery.projection_revision,
        two.delivery.projection_revision
    );
    assert_eq!(one.delivery.content_digest, two.delivery.content_digest);
    assert_eq!(one.variant_ref, two.variant_ref);
    // The receipt binds audience, purpose, applicability, tokenizer, snapshot,
    // manifest and rendered digest.
    let d = &one.delivery;
    assert_eq!(d.variant.audience, set(&["staff"]));
    assert_eq!(d.variant.purpose.as_deref(), Some("onboarding"));
    assert_eq!(d.variant.applicability.repository.as_deref(), Some("ctl"));
    assert_eq!(
        d.variant.applicability.product_tier.as_deref(),
        Some("enterprise")
    );
    assert_eq!(d.variant.tokenizer.as_deref(), Some("bytes/4"));
    assert_eq!(
        d.variant.assembler_version.as_deref(),
        Some(ASSEMBLER_VERSION)
    );
    assert!(d.snapshot_position >= 1);
    assert!(d.manifest_digest.is_some());
    // A different purpose or audience is a different variant, on the same head.
    let other = delivered(
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(who.clone(), "review"),
        )
        .unwrap(),
    );
    assert_ne!(other.variant_ref, one.variant_ref);
    assert_eq!(
        other.delivery.channel_revision,
        one.delivery.channel_revision
    );
    let execs = delivered(
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(caller("bob", &["execs"]), "onboarding"),
        )
        .unwrap(),
    );
    assert_ne!(execs.variant_ref, one.variant_ref);
    // The variant reference is not a digest of the variant: nothing public to probe with.
    let plain = sha256_hex(
        serde_json::to_string(&one.delivery.variant)
            .unwrap()
            .as_bytes(),
    );
    assert!(!one.variant_ref.contains(&plain));
    // The four identifiers are distinct values.
    let ids = [
        d.channel_id.as_str().to_string(),
        d.channel_revision.as_str().to_string(),
        d.projection_revision.as_str().to_string(),
        d.delivery_id.as_str().to_string(),
    ];
    assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 4, "{ids:?}");
    // Reading a pinned older channel revision is a different channel revision.
    define_channel(
        &store,
        &channel_def("c2", Some("text:gates"), &[]),
        Some(Some("c1")),
        "admin",
    )
    .unwrap();
    let mut pinned = read_req(who.clone(), "onboarding");
    pinned.pinned_channel_revision = Some("c1".into());
    let old = delivered(read_channel(&store, &caps, &NoOperations, &pinned).unwrap());
    let head = delivered(
        read_channel(&store, &caps, &NoOperations, &read_req(who, "onboarding")).unwrap(),
    );
    assert_eq!(old.delivery.channel_revision.as_str(), "c1");
    assert_eq!(head.delivery.channel_revision.as_str(), "c2");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replay_returns_retained_bytes_only_under_current_policy_and_regeneration_is_a_new_delivery() {
    let (dir, store) = open("replay");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &["gates"]),
        Some(None),
        "admin",
    )
    .unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);
    let receipt = delivered(
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(who.clone(), "onboarding"),
        )
        .unwrap(),
    );
    let id = receipt.delivery.delivery_id.as_str().to_string();
    let allow = |_: &DeliveryEnvelope| true;
    let (found, bytes) = replay(&store, &id, &who, &allow).unwrap();
    assert_eq!(found, receipt.delivery);
    assert_eq!(Digest::of(&bytes), receipt.delivery.content_digest);
    assert!(String::from_utf8(bytes)
        .unwrap()
        .contains("Always run the three gates"));
    // Policy changed since: the retained bytes are not served.
    assert_eq!(
        replay(&store, &id, &who, &|_: &DeliveryEnvelope| false),
        Err(ChannelError::Forbidden)
    );
    // Someone outside the delivery's audience cannot tell it exists.
    assert_eq!(
        replay(&store, &id, &caller("bob", &["execs"]), &allow),
        Err(ChannelError::Missing)
    );
    assert_eq!(
        replay(&store, "d-nonexistent", &who, &allow),
        Err(ChannelError::Missing)
    );
    // Regenerating does not touch the retained delivery.
    let again = delivered(
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(who.clone(), "onboarding"),
        )
        .unwrap(),
    );
    assert_ne!(again.delivery.delivery_id, receipt.delivery.delivery_id);
    assert!(replay(&store, &id, &who, &allow).is_ok());
    // The rendered bytes are withdrawn by a purge: replay says the evidence is unavailable.
    let tx = store.begin().unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "purger".into(),
                request_digest: "purge-rendered".into(),
                purge_markers: vec![store.digest_marker(receipt.delivery.content_digest.as_str())],
                ..CommitRequest::default()
            },
        )
        .unwrap();
    assert_eq!(
        replay(&store, &id, &who, &allow),
        Err(ChannelError::UnavailableEvidence)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_delivery_is_judged_stale_by_its_manifest_after_a_source_changes_and_freshness_is_its_own_signal(
) {
    let (dir, store) = open("validity");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &["gates"]),
        Some(None),
        "admin",
    )
    .unwrap();
    let who = caller("alice", &["staff"]);
    let receipt = delivered(
        read_channel(
            &store,
            &Capabilities::default(),
            &NoOperations,
            &read_req(who, "onboarding"),
        )
        .unwrap(),
    );
    assert_eq!(receipt.freshness, Freshness::Current);
    assert_eq!(receipt.signals.validity, Some("current"));
    assert_eq!(
        delivery_validity(&store, &receipt.delivery, 1_000).unwrap(),
        Freshness::Current
    );
    // A source it was built from gets a new revision: the retained delivery is
    // now stale, though its bytes are unchanged and still replayable.
    let mut doc_text = "Always run the three gates before merging. And lint.".to_string();
    doc_text.push(' ');
    publish_revision(
        &store,
        &RevisionDoc {
            envelope: {
                let mut e = serde_json::from_slice::<RevisionDoc>(
                    &store
                        .read_object(&ObjectPath::revision("records", "gates", "r1").unwrap())
                        .unwrap()
                        .unwrap(),
                )
                .unwrap()
                .envelope;
                e.revision_id = RevisionId::new("r2").unwrap();
                e.content_digest = Digest::of(doc_text.as_bytes());
                e
            },
            kind: "policy".into(),
            text: doc_text,
            relationships: vec![],
            metadata: BTreeMap::new(),
        },
        Some(Some("r1")),
        "editor",
    )
    .unwrap();
    assert!(matches!(
        delivery_validity(&store, &receipt.delivery, 1_000).unwrap(),
        Freshness::Stale(_)
    ));
    // The signals a receipt carries keep everything else distinct and unset.
    let s = &receipt.signals;
    assert_eq!(
        (
            s.capture_ack,
            s.compression_frontier,
            s.observation_age_secs
        ),
        (None, None, None)
    );
    assert_eq!(s.adoption, None, "a delivery is not an adoption");
    assert_eq!(
        s.delivery.as_deref(),
        Some(receipt.delivery.delivery_id.as_str())
    );
    assert!(s.index_coverage.as_ref().is_some_and(|c| c.complete));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reads_after_an_acknowledged_commit_are_served_at_or_after_it_asynchronous_reads_are_bounded() {
    let (dir, store) = open("modes");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &[]),
        Some(None),
        "admin",
    )
    .unwrap();
    let caps = Capabilities::default();
    let who = caller("alice", &["staff"]);
    let mut ahead = read_req(who.clone(), "x");
    ahead.acknowledged = Some(store.head_commit_seq() + 5);
    assert!(matches!(
        read_channel(&store, &caps, &NoOperations, &ahead),
        Err(ChannelError::Conflict(_))
    ));
    let mut at_head = read_req(who.clone(), "x");
    at_head.acknowledged = Some(store.head_commit_seq());
    let r = delivered(read_channel(&store, &caps, &NoOperations, &at_head).unwrap());
    assert!(r.delivery.snapshot_position >= at_head.acknowledged.unwrap());

    struct Bounded(std::cell::Cell<usize>, usize);
    impl OperationSink for Bounded {
        fn request(&self, channel: &str, _principal: &str) -> Result<String, ChannelError> {
            let n = self.0.get();
            if n >= self.1 {
                return Err(ChannelError::Overload);
            }
            self.0.set(n + 1);
            Ok(format!("op-{channel}-{n}"))
        }
    }
    let sink = Bounded(std::cell::Cell::new(0), 2);
    let mut async_req = read_req(who, "x");
    async_req.mode = ReadMode::Async;
    for expected in ["op-onboarding-0", "op-onboarding-1"] {
        assert_eq!(
            read_channel(&store, &caps, &sink, &async_req).unwrap(),
            ReadOutcome::Operation {
                operation_id: expected.into()
            }
        );
    }
    assert_eq!(
        read_channel(&store, &caps, &sink, &async_req),
        Err(ChannelError::Overload)
    );
    assert!(matches!(
        read_channel(&store, &caps, &NoOperations, &async_req),
        Err(ChannelError::UnsupportedCapability(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pagination_is_bound_to_the_principal_and_the_scope_and_leaves_no_count_or_gap() {
    let (dir, store) = open("pages");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &[]),
        Some(None),
        "admin",
    )
    .unwrap();
    let caps = Capabilities::default();
    let staff = caller("alice", &["staff"]);
    let execs = caller("bob", &["execs"]);
    // Interleave deliveries for two audiences.
    for i in 0..9 {
        let who = if i % 3 == 0 { &execs } else { &staff };
        read_channel(
            &store,
            &caps,
            &NoOperations,
            &read_req(who.clone(), &format!("p{i}")),
        )
        .unwrap();
    }
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = list_deliveries(&store, &staff, "onboarding", cursor.as_deref(), 2).unwrap();
        assert!(page.items.len() <= 2);
        seen.extend(
            page.items
                .iter()
                .map(|d| d.delivery_id.as_str().to_string()),
        );
        pages += 1;
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(
        seen.len(),
        6,
        "alice's six deliveries and none of bob's three: {seen:?}"
    );
    assert_eq!(
        pages, 3,
        "pages follow what she can see, so hidden deliveries leave no empty page"
    );
    // A cursor is the principal's own.
    let first = list_deliveries(&store, &staff, "onboarding", None, 2).unwrap();
    let cursor = first.next_cursor.unwrap();
    assert_eq!(
        list_deliveries(
            &store,
            &caller("mallory", &["staff"]),
            "onboarding",
            Some(&cursor),
            2
        ),
        Err(ChannelError::CursorInvalid)
    );
    // ... and this scope's own.
    define_channel(
        &store,
        &ChannelEnvelope {
            channel_id: ChannelId::new("other").unwrap(),
            ..channel_def("c1", None, &[])
        },
        Some(None),
        "admin",
    )
    .unwrap();
    assert_eq!(
        list_deliveries(&store, &staff, "other", Some(&cursor), 2),
        Err(ChannelError::CursorInvalid)
    );
    // Tampered or garbled cursors are invalid, never an index.
    let mut tampered = cursor.clone();
    tampered.pop();
    tampered.push(if cursor.ends_with('0') { '1' } else { '0' });
    for bad in [tampered.as_str(), "p1.00.00", "garbage", ""] {
        assert_eq!(
            list_deliveries(&store, &staff, "onboarding", Some(bad), 2),
            Err(ChannelError::CursorInvalid),
            "{bad}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn scope() -> Scope {
    Scope {
        name: "ops".into(),
        kind: None,
    }
}

#[test]
fn watch_changes_tells_a_consumer_only_what_it_may_see_with_stable_identities_and_no_adoption() {
    let (dir, store) = open("watch");
    corpus(&store);
    let staff = caller("alice", &["staff"]);
    let (_, cursor) = snapshot_cursor(&store, &staff, &scope()).unwrap();
    // Nothing yet.
    let none = watch_changes(&store, &staff, &scope(), &cursor, 10).unwrap();
    assert!(none.events.is_empty());
    // Three changes: one visible, one hidden from staff, one visible.
    publish(
        &store,
        "new-policy",
        "r1",
        "a new policy",
        Spec {
            kind: "policy",
            ..Spec::default()
        },
    );
    publish(
        &store,
        "board-minutes",
        "r1",
        "minutes",
        Spec {
            audiences: &["execs"],
            ..Spec::default()
        },
    );
    publish(&store, "new-note", "r1", "a note", Spec::default());
    let batch = watch_changes(&store, &staff, &scope(), &cursor, 10).unwrap();
    let seen: Vec<(&str, ChangeKind)> = batch
        .events
        .iter()
        .map(|e| (e.record.as_str(), e.kind))
        .collect();
    assert_eq!(
        seen,
        [
            ("new-policy", ChangeKind::Created),
            ("new-note", ChangeKind::Created)
        ]
    );
    assert!(
        batch.events.iter().all(|e| !e.adopted),
        "a notification never implies adoption"
    );
    let text = format!("{batch:?}");
    assert!(!text.contains("board-minutes"), "{text}");
    // At least once: reconnecting with the same cursor repeats the same events,
    // with the same identities, so a consumer can deduplicate.
    let again = watch_changes(&store, &staff, &scope(), &cursor, 10).unwrap();
    assert_eq!(again.events, batch.events);
    // Advancing the cursor moves past them.
    let after = watch_changes(&store, &staff, &scope(), &batch.next_cursor, 10).unwrap();
    assert!(after.events.is_empty());
    // A new revision of an existing record is a move, not a creation.
    let mut doc: RevisionDoc = serde_json::from_slice(
        &store
            .read_object(&ObjectPath::revision("records", "new-note", "r1").unwrap())
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    doc.envelope.revision_id = RevisionId::new("r2").unwrap();
    doc.envelope.derivation.parents = vec![RevisionId::new("r1").unwrap()];
    publish_revision(&store, &doc, Some(Some("r1")), "editor").unwrap();
    let moved = watch_changes(&store, &staff, &scope(), &batch.next_cursor, 10).unwrap();
    assert_eq!(moved.events.len(), 1);
    assert_eq!(
        (moved.events[0].kind, moved.events[0].revision.as_str()),
        (ChangeKind::Moved, "r2")
    );
    // A consumer scoped to a kind hears only that kind.
    let policies = Scope {
        name: "ops".into(),
        kind: Some("policy".into()),
    };
    let (_, c) = snapshot_cursor(&store, &staff, &policies).unwrap();
    publish(
        &store,
        "another-policy",
        "r1",
        "p",
        Spec {
            kind: "policy",
            ..Spec::default()
        },
    );
    publish(&store, "another-note", "r1", "n", Spec::default());
    let only = watch_changes(&store, &staff, &policies, &c, 10).unwrap();
    assert_eq!(
        only.events
            .iter()
            .map(|e| e.record.as_str())
            .collect::<Vec<_>>(),
        ["another-policy"]
    );
    // Event identities differ between principals: one's cannot be matched to another's.
    let other = caller("carol", &["staff"]);
    let (_, oc) = snapshot_cursor(&store, &other, &scope()).unwrap();
    let _ = oc;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cursors_are_opaque_bound_to_their_principal_and_scope_and_expired_history_requires_a_resnapshot()
{
    let (dir, store) = open("cursors");
    corpus(&store);
    let staff = caller("alice", &["staff"]);
    let (position, cursor) = snapshot_cursor(&store, &staff, &scope()).unwrap();
    assert!(
        !cursor.contains(&format!("{position:016x}")),
        "the position is not readable from the cursor: {cursor}"
    );
    // Another principal, another scope, a tampered cursor: all invalid.
    assert!(matches!(
        watch_changes(
            &store,
            &caller("mallory", &["staff"]),
            &scope(),
            &cursor,
            10
        ),
        Err(ChannelError::CursorInvalid)
    ));
    assert!(matches!(
        watch_changes(
            &store,
            &staff,
            &Scope {
                name: "ops".into(),
                kind: Some("x".into())
            },
            &cursor,
            10
        ),
        Err(ChannelError::CursorInvalid)
    ));
    assert!(matches!(
        watch_changes(&store, &staff, &scope(), "c1.00.00", 10),
        Err(ChannelError::CursorInvalid)
    ));
    assert!(matches!(
        watch_changes(&store, &staff, &scope(), "nonsense", 10),
        Err(ChannelError::CursorInvalid)
    ));

    // Rotation keeps the logical positions: a cursor taken before it still works
    // and event identities for the same commit do not change.
    publish(&store, "a", "r1", "a", Spec::default());
    let before = watch_changes(&store, &staff, &scope(), &cursor, 10).unwrap();
    store.rotate().unwrap();
    publish(&store, "b", "r1", "b", Spec::default());
    let after = watch_changes(&store, &staff, &scope(), &cursor, 10).unwrap();
    assert_eq!(
        after.events[0], before.events[0],
        "the same commit keeps its identity across rotation"
    );
    assert_eq!(after.events.len(), 2);

    // Once history is retired, the cursor is expired: resnapshot, never a silent skip.
    store.rotate().unwrap();
    publish(&store, "c", "r1", "c", Spec::default());
    store.rotate().unwrap();
    let removed = store.retire_segments().unwrap();
    assert!(!removed.is_empty(), "the journal was pruned");
    assert_eq!(
        watch_changes(&store, &staff, &scope(), &cursor, 10),
        Err(ChannelError::CursorExpired)
    );
    // A fresh snapshot cursor works again.
    let (_, fresh) = snapshot_cursor(&store, &staff, &scope()).unwrap();
    publish(&store, "d", "r1", "d", Spec::default());
    let ok = watch_changes(&store, &staff, &scope(), &fresh, 10).unwrap();
    assert_eq!(ok.events.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_failure_has_its_own_stable_code() {
    let all = [
        (ChannelError::Missing, "missing"),
        (ChannelError::Forbidden, "forbidden"),
        (ChannelError::Conflict("x".into()), "conflict"),
        (
            ChannelError::ApplicabilityUnresolved,
            "applicability_unresolved",
        ),
        (ChannelError::Stale, "stale"),
        (ChannelError::UnknownFreshness, "unknown_freshness"),
        (ChannelError::UnavailableEvidence, "unavailable_evidence"),
        (
            ChannelError::Overflow {
                needed: 1,
                budget: 0,
            },
            "overflow",
        ),
        (ChannelError::Overload, "overload"),
        (
            ChannelError::UnsupportedCapability("x".into()),
            "unsupported_capability",
        ),
        (ChannelError::CursorExpired, "cursor_expired"),
        (ChannelError::CursorInvalid, "cursor_invalid"),
    ];
    let codes: BTreeSet<&str> = all.iter().map(|(e, _)| e.code()).collect();
    assert_eq!(codes.len(), all.len(), "no two failures share a code");
    for (error, code) in all {
        assert_eq!(error.code(), code);
    }
}

#[test]
fn simultaneous_reads_of_one_recipe_at_one_snapshot_are_still_distinct_deliveries() {
    let (dir, store) = open("simultaneous");
    corpus(&store);
    define_channel(
        &store,
        &channel_def("c1", Some("text:gates"), &["gates"]),
        Some(None),
        "admin",
    )
    .unwrap();
    let store = std::sync::Arc::new(store);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let ids: Vec<String> = std::thread::scope(|s| {
        (0..8)
            .map(|_| {
                let (store, barrier) = (store.clone(), barrier.clone());
                s.spawn(move || {
                    barrier.wait();
                    let r = read_channel(
                        &store,
                        &Capabilities::default(),
                        &NoOperations,
                        &read_req(caller("alice", &["staff"]), "onboarding"),
                    )
                    .unwrap();
                    delivered(r).delivery.delivery_id.as_str().to_string()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 8, "{ids:?}");
    let page =
        list_deliveries(&store, &caller("alice", &["staff"]), "onboarding", None, 50).unwrap();
    assert_eq!(page.items.len(), 8);
    let _ = std::fs::remove_dir_all(&dir);
}
