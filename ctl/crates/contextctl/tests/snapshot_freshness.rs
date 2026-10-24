//! `ctx-snapshot-freshness`: truthful freshness
//! (`docs/contextctl/architecture.md` §5). Every case changes authoritative
//! state and asks for validity at once, with no invalidation dispatcher in the
//! picture: a paused dispatcher must never make a superseded projection read as
//! current.

use contextctl::capture::{
    AdapterDeclaration, CaptureClass, CaptureStream, EventId, EventInput, Truncation,
};
use contextctl::freshness::*;
use contextctl::schema::{Identifier, NamespaceId, ProducerId, StreamId};
use contextctl::sha256_hex;
use contextctl::store::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-fresh-{name}-{}-{}",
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

fn open(root: &std::path::Path, ns: &str) -> NamespaceStore {
    NamespaceStore::open(root, &NamespaceId::new(ns).unwrap()).unwrap()
}

/// Publish revision `rev` of `<kind>/<id>`; returns the commit position.
fn publish(store: &NamespaceStore, kind: &str, id: &str, rev: &str, body: &str) -> u64 {
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision(kind, id, rev).unwrap(),
            body.as_bytes(),
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: sha256_hex(format!("{kind}/{id}/{rev}").as_bytes()),
                ..CommitRequest::default()
            },
        )
        .unwrap()
        .commit_seq
}

fn exact(kind: &str, id: &str, rev: &str, body: &str) -> ExactRevision {
    ExactRevision {
        kind: kind.into(),
        id: id.into(),
        revision: rev.into(),
        digest: sha256_hex(body.as_bytes()),
    }
}

fn head_dep(key: &str, rev: Option<&str>) -> HeadDependency {
    HeadDependency {
        key: key.into(),
        revision: rev.map(String::from),
    }
}

fn snap(store: &NamespaceStore) -> ReadSnapshot {
    pin(store, None).unwrap()
}

fn verdict(store: &NamespaceStore, cert: &DependencyCertificate) -> Freshness {
    validate(&snap(store), cert, 1_000)
}

const NOW: u64 = 1_000;

/// A projection built from `sources/doc@r1`, the policy and the template.
fn base(store: &NamespaceStore) -> DependencyCertificate {
    publish(store, "sources", "doc", "r1", "source one");
    publish(store, "policies", "access", "p1", "policy one");
    publish(store, "templates", "layout", "t1", "template one");
    DependencyCertificate {
        subject: "projection".into(),
        exact: vec![exact("sources", "doc", "r1", "source one")],
        live_heads: vec![head_dep("sources/doc", Some("r1"))],
        policies: vec![head_dep("policies/access", Some("p1"))],
        templates: vec![head_dep("templates/layout", Some("t1"))],
        ..DependencyCertificate::default()
    }
}

#[test]
fn a_read_after_an_acknowledged_commit_is_served_at_or_after_it_or_refused() {
    let root = scratch("pin");
    let store = open(&root, "ctl");
    let s = publish(&store, "sources", "a", "r1", "one");
    let snapshot = pin(&store, Some(s)).unwrap();
    assert!(snapshot.current_at() >= s);
    assert_eq!(
        snapshot.statement(),
        SnapshotRef {
            namespace: "ctl".into(),
            current_at: snapshot.current_at()
        }
    );
    // A position the store has not reached cannot be served from an older one.
    let err = pin(&store, Some(s + 5)).unwrap_err();
    assert_eq!(
        err,
        FreshnessError::BehindAcknowledged {
            acknowledged: s + 5,
            current_at: s
        }
    );
    // The snapshot is one position: later commits do not change it.
    publish(&store, "sources", "a", "r2", "two");
    assert_eq!(snapshot.head("sources/a"), Some("r1"));
    assert_eq!(snap(&store).head("sources/a"), Some("r2"));
    assert!(snap(&store).current_at() > snapshot.current_at());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cross_namespace_reads_carry_a_version_vector_and_claim_no_global_order() {
    let root = scratch("vector");
    let a = open(&root, "alpha");
    let b = open(&root, "beta");
    publish(&a, "sources", "x", "r1", "a1");
    publish(&b, "sources", "y", "r1", "b1");
    let first = cross_namespace(vec![
        (snap(&a).statement(), Freshness::Current),
        (snap(&b).statement(), Freshness::Current),
    ]);
    assert_eq!(first.vector.get("alpha"), Some(1));
    assert_eq!(first.vector.get("beta"), Some(1));
    assert_eq!(first.per_namespace.len(), 2);
    // Each namespace advances on its own.
    publish(&a, "sources", "x", "r2", "a2");
    let second = cross_namespace(vec![
        (snap(&a).statement(), Freshness::Current),
        (snap(&b).statement(), Freshness::Current),
    ]);
    assert_eq!(second.vector.compare(&first.vector), VectorOrder::After);
    assert_eq!(first.vector.compare(&second.vector), VectorOrder::Before);
    // Reads of different namespaces at different times are concurrent: neither
    // history is ordered against the other, and the vector says so.
    publish(&b, "sources", "y", "r2", "b2");
    let only_a = cross_namespace(vec![(snap(&a).statement(), Freshness::Current)]);
    let mut stale_a = VersionVector::new();
    stale_a.observe("alpha", 1);
    stale_a.observe("beta", 2);
    assert_eq!(only_a.vector.compare(&stale_a), VectorOrder::Concurrent);
    assert!(!only_a.vector.covers(&stale_a) && !stale_a.covers(&only_a.vector));
    // A vector only moves forward.
    let mut v = VersionVector::new();
    v.observe("alpha", 5);
    v.observe("alpha", 3);
    assert_eq!(v.get("alpha"), Some(5));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_certificate_holds_until_something_it_depends_on_changes_with_no_dispatcher_involved() {
    let root = scratch("heads");
    let store = open(&root, "ctl");
    let cert = base(&store);
    assert_eq!(verdict(&store, &cert), Freshness::Current);

    // The source is edited: a new revision becomes the head. Nothing dispatched
    // an invalidation, yet the projection is stale on the very next read.
    publish(&store, "sources", "doc", "r2", "source two");
    let stale = verdict(&store, &cert);
    assert!(
        matches!(&stale, Freshness::Stale(r) if r.iter().any(|x| matches!(x, Reason::HeadMoved { key, expected: Some(e), actual: Some(a), .. } if key == "sources/doc" && e == "r1" && a == "r2"))),
        "{stale:?}"
    );

    // The policy and the template are checked the same way, each on its own.
    for (kind, id, rev, expected_key) in [
        ("policies", "access", "p2", "policies/access"),
        ("templates", "layout", "t2", "templates/layout"),
    ] {
        let store = open(&scratch(&format!("heads-{kind}")), "ctl");
        let cert = base(&store);
        assert_eq!(verdict(&store, &cert), Freshness::Current);
        publish(&store, kind, id, rev, "changed");
        let v = verdict(&store, &cert);
        assert!(
            matches!(&v, Freshness::Stale(r) if r.iter().any(|x| matches!(x, Reason::HeadMoved { key, .. } if key == expected_key))),
            "{kind}: {v:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn schemas_applicability_and_absent_heads_are_dependencies_too() {
    let root = scratch("others");
    let store = open(&root, "ctl");
    publish(&store, "domains", "schema", "s1", "schema one");
    publish(&store, "records", "audience", "a1", "audience one");
    let cert = DependencyCertificate {
        subject: "projection".into(),
        schemas: vec![head_dep("domains/schema", Some("s1"))],
        applicability: vec![head_dep("records/audience", Some("a1"))],
        live_heads: vec![head_dep("sources/not-yet", None)],
        ..DependencyCertificate::default()
    };
    assert_eq!(verdict(&store, &cert), Freshness::Current);
    publish(&store, "domains", "schema", "s2", "schema two");
    assert!(matches!(verdict(&store, &cert), Freshness::Stale(_)));
    let store2 = open(&scratch("others2"), "ctl");
    publish(&store2, "records", "audience", "a1", "audience one");
    publish(&store2, "domains", "schema", "s1", "schema one");
    let cert2 = DependencyCertificate {
        schemas: vec![head_dep("domains/schema", Some("s1"))],
        applicability: vec![head_dep("records/audience", Some("a1"))],
        live_heads: vec![head_dep("sources/not-yet", None)],
        subject: "p".into(),
        ..DependencyCertificate::default()
    };
    publish(&store2, "records", "audience", "a2", "audience two");
    assert!(matches!(verdict(&store2, &cert2), Freshness::Stale(_)));
    // A head expected absent that has appeared.
    let store3 = open(&scratch("others3"), "ctl");
    publish(&store3, "domains", "schema", "s1", "schema one");
    publish(&store3, "records", "audience", "a1", "audience one");
    let cert3 = DependencyCertificate {
        schemas: vec![head_dep("domains/schema", Some("s1"))],
        applicability: vec![head_dep("records/audience", Some("a1"))],
        live_heads: vec![head_dep("sources/not-yet", None)],
        subject: "p".into(),
        ..DependencyCertificate::default()
    };
    assert_eq!(verdict(&store3, &cert3), Freshness::Current);
    publish(&store3, "sources", "not-yet", "r1", "now it exists");
    assert!(matches!(verdict(&store3, &cert3), Freshness::Stale(_)));
}

fn selector(store: &NamespaceStore, bound: u32) -> SelectorDependency {
    let snapshot = snap(store);
    SelectorDependency {
        selector_id: "docs".into(),
        selector_revision: "v1".into(),
        kind: "sources".into(),
        scope_prefix: "docs-".into(),
        membership_digest: membership_digest(snapshot.store(), "sources", "docs-", bound).unwrap(),
        max_members: bound,
    }
}

#[test]
fn selector_membership_is_checked_exactly_and_an_unevaluable_selector_is_unavailable_not_current() {
    let root = scratch("selector");
    let store = open(&root, "ctl");
    publish(&store, "sources", "docs-a", "r1", "a");
    publish(&store, "sources", "docs-b", "r1", "b");
    publish(&store, "sources", "other", "r1", "unrelated");
    let cert = DependencyCertificate {
        subject: "index".into(),
        selectors: vec![selector(&store, 10)],
        ..DependencyCertificate::default()
    };
    assert_eq!(verdict(&store, &cert), Freshness::Current);
    // An unrelated source changes nothing about the selector's set.
    publish(&store, "sources", "other", "r2", "still unrelated");
    assert_eq!(verdict(&store, &cert), Freshness::Current);
    // A member's revision changes: the exact membership digest differs.
    publish(&store, "sources", "docs-a", "r2", "a changed");
    assert!(
        matches!(verdict(&store, &cert), Freshness::Stale(r) if matches!(r[0], Reason::MembershipChanged { .. }))
    );

    // A new member joins.
    let store2 = open(&scratch("selector2"), "ctl");
    publish(&store2, "sources", "docs-a", "r1", "a");
    let cert2 = DependencyCertificate {
        subject: "index".into(),
        selectors: vec![selector(&store2, 10)],
        ..DependencyCertificate::default()
    };
    assert_eq!(verdict(&store2, &cert2), Freshness::Current);
    publish(&store2, "sources", "docs-new", "r1", "joined");
    assert!(matches!(verdict(&store2, &cert2), Freshness::Stale(_)));

    // Past its bound the selector cannot be evaluated directly: not current.
    let store3 = open(&scratch("selector3"), "ctl");
    for i in 0..4 {
        publish(&store3, "sources", &format!("docs-{i}"), "r1", "x");
    }
    let mut dep = selector(&store3, 10);
    dep.max_members = 3;
    let cert3 = DependencyCertificate {
        subject: "index".into(),
        selectors: vec![dep],
        ..DependencyCertificate::default()
    };
    assert!(
        matches!(verdict(&store3, &cert3), Freshness::Unavailable(r) if matches!(r[0], Reason::SelectorTooLarge { bound: 3, .. }))
    );
}

#[test]
fn an_invalid_ancestor_is_found_through_the_descendants_certificate_before_anything_regenerates() {
    let root = scratch("transitive");
    let store = open(&root, "ctl");
    publish(&store, "sources", "raw", "r1", "raw one");
    let ancestor = DependencyCertificate {
        subject: "summary".into(),
        live_heads: vec![head_dep("sources/raw", Some("r1"))],
        ..DependencyCertificate::default()
    };
    publish(&store, "records", "summary", "s1", "summary of raw one");
    // The descendant was built from the ancestor's output and says nothing
    // directly about the raw source.
    let descendant = DependencyCertificate {
        subject: "briefing".into(),
        live_heads: vec![head_dep("records/summary", Some("s1"))],
        ancestors: vec![ancestor],
        ..DependencyCertificate::default()
    };
    assert_eq!(verdict(&store, &descendant), Freshness::Current);
    // The raw source changes. The summary record has not been regenerated and
    // its head has not moved, yet the briefing is stale.
    publish(&store, "sources", "raw", "r2", "raw two");
    let v = verdict(&store, &descendant);
    let Freshness::Stale(reasons) = &v else {
        panic!("{v:?}")
    };
    assert!(reasons.iter().any(|r| matches!(r, Reason::HeadMoved { subject, key, .. } if subject == "summary" && key == "sources/raw")), "{reasons:?}");
    assert!(!reasons
        .iter()
        .any(|r| matches!(r, Reason::HeadMoved { subject, .. } if subject == "briefing")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_purged_or_missing_exact_revision_is_not_current_and_the_two_are_told_apart() {
    let root = scratch("purge");
    let store = open(&root, "ctl");
    let cert = base(&store);
    assert_eq!(verdict(&store, &cert), Freshness::Current);
    // A purge marker for the exact revision the section was built from.
    let tx = store.begin().unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: "purge".into(),
                purge_markers: vec![store.path_marker("sources/doc/revisions/r1.jsonl")],
                ..CommitRequest::default()
            },
        )
        .unwrap();
    let v = verdict(&store, &cert);
    assert!(
        matches!(&v, Freshness::Stale(r) if r.iter().any(|x| matches!(x, Reason::RevisionPurged { .. }))),
        "{v:?}"
    );
    // A revision the store never retained is evidence it cannot see.
    let ghost = DependencyCertificate {
        subject: "p".into(),
        exact: vec![exact("sources", "doc", "r99", "never published")],
        ..DependencyCertificate::default()
    };
    assert!(
        matches!(verdict(&store, &ghost), Freshness::Unavailable(r) if matches!(r[0], Reason::RevisionNotRetained { .. }))
    );
    // The right revision with the wrong digest is not the revision built from.
    let altered = DependencyCertificate {
        subject: "p".into(),
        exact: vec![exact("policies", "access", "p1", "not the policy body")],
        ..DependencyCertificate::default()
    };
    assert!(
        matches!(verdict(&store, &altered), Freshness::Stale(r) if matches!(r[0], Reason::RevisionAltered { .. }))
    );
    // A certificate that depends on nothing proves nothing.
    let empty = DependencyCertificate {
        subject: "p".into(),
        ..DependencyCertificate::default()
    };
    assert!(
        matches!(verdict(&store, &empty), Freshness::Unavailable(r) if matches!(r[0], Reason::NoEvidence { .. }))
    );
}

#[test]
fn an_expired_observation_lease_is_unknown_even_when_the_last_seen_digest_is_unchanged() {
    let root = scratch("lease");
    let store = open(&root, "ctl");
    publish(&store, "sources", "mirror", "r1", "mirrored");
    let cert = DependencyCertificate {
        subject: "external".into(),
        live_heads: vec![head_dep("sources/mirror", Some("r1"))],
        observations: vec![ObservationLease {
            source: "tracker".into(),
            last_digest: sha256_hex(b"external state"),
            observed_at_commit: 1,
            valid_until: 2_000,
        }],
        ..DependencyCertificate::default()
    };
    let snapshot = snap(&store);
    assert_eq!(validate(&snapshot, &cert, 1_999), Freshness::Current);
    assert_eq!(
        validate(&snapshot, &cert, 2_000),
        Freshness::Current,
        "valid through the deadline"
    );
    let late = validate(&snapshot, &cert, 2_001);
    assert!(
        matches!(&late, Freshness::Unknown(r) if matches!(r[0], Reason::ObservationExpired { valid_until: 2_000, .. })),
        "{late:?}"
    );
    // A known change still outranks an unknown one.
    publish(&store, "sources", "mirror", "r2", "moved");
    assert!(matches!(
        validate(&snap(&store), &cert, 2_001),
        Freshness::Stale(_)
    ));
}

#[test]
fn a_validity_result_is_reused_only_at_the_snapshot_it_was_proven_at() {
    let root = scratch("cache");
    let store = open(&root, "ctl");
    let cert = base(&store);
    let mut cache = ValidityCache::new();
    let at = snap(&store);
    assert_eq!(cache.validate(&at, &cert, NOW), (Freshness::Current, false));
    assert_eq!(
        cache.validate(&at, &cert, NOW),
        (Freshness::Current, true),
        "same snapshot: reused"
    );
    publish(&store, "sources", "doc", "r2", "source two");
    let (verdict, reused) = cache.validate(&snap(&store), &cert, NOW);
    assert!(!reused, "a later snapshot is revalidated, never assumed");
    assert!(matches!(verdict, Freshness::Stale(_)));
    // The old snapshot's proof is still what it was at that position.
    assert_eq!(cache.validate(&at, &cert, NOW), (Freshness::Current, true));
}

fn doc(
    input: SnapshotRef,
    sections: Vec<(&str, bool, DependencyCertificate)>,
) -> DocumentCandidate {
    DocumentCandidate {
        input_snapshot: input,
        sections: sections
            .into_iter()
            .map(|(id, required, certificate)| SectionCandidate {
                id: id.into(),
                required,
                certificate,
            })
            .collect(),
    }
}

fn options(now: u64) -> DeliverOptions {
    DeliverOptions {
        now,
        ..DeliverOptions::default()
    }
}

#[test]
fn delivery_revalidates_at_a_fresh_snapshot_and_keeps_the_input_snapshot_separate() {
    let root = scratch("deliver");
    let store = open(&root, "ctl");
    let cert = base(&store);
    let input = snap(&store).statement();
    let candidate = doc(input.clone(), vec![("body", true, cert)]);
    // Unchanged: delivered current, at the delivery snapshot.
    let ok = deliver(&store, &candidate, &options(NOW)).unwrap();
    assert!(ok.freshness.is_current());
    assert_eq!(ok.disposition, Disposition::Current);
    assert_eq!(ok.delivery_snapshot.current_at, input.current_at);
    // Edits land while the candidate was being generated and delivered.
    let s = publish(&store, "sources", "doc", "r2", "source two");
    let mut raced = options(NOW);
    raced.acknowledged = Some(s);
    raced.regeneration_deadline = Some(NOW + 600);
    raced.regeneration_estimate_secs = 60;
    let late = deliver(&store, &candidate, &raced).unwrap();
    assert!(matches!(late.freshness, Freshness::Stale(_)));
    assert_eq!(
        late.input_snapshot, input,
        "what it was generated from is unchanged"
    );
    assert!(
        late.delivery_snapshot.current_at >= s
            && late.delivery_snapshot.current_at > input.current_at
    );
    assert_eq!(
        late.disposition,
        Disposition::Historical {
            regenerate_before: Some(NOW + 600)
        }
    );
    // Regeneration that cannot finish inside the deadline is said so.
    let mut tight = raced;
    tight.regeneration_estimate_secs = 900;
    assert_eq!(
        deliver(&store, &candidate, &tight).unwrap().disposition,
        Disposition::RegenerationOverBudget
    );
    // A delivery after an acknowledgement this store has not reached is refused.
    let mut ahead = options(NOW);
    ahead.acknowledged = Some(s + 10);
    assert!(deliver(&store, &candidate, &ahead).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_running_refresh_never_upgrades_stale_content_and_revocation_racing_delivery_is_caught() {
    let root = scratch("running");
    let store = open(&root, "ctl");
    let cert = base(&store);
    let candidate = doc(snap(&store).statement(), vec![("body", true, cert)]);
    // The policy is revoked (a new policy head) while a refresh is running.
    publish(
        &store,
        "policies",
        "access",
        "p2-revoked",
        "access withdrawn",
    );
    let mut opts = options(NOW);
    opts.operation = OperationStatus::RefreshRunning;
    let report = deliver(&store, &candidate, &opts).unwrap();
    assert!(matches!(report.freshness, Freshness::Stale(_)));
    assert_eq!(
        report.operation,
        OperationStatus::RefreshRunning,
        "operation state is its own value"
    );
    assert!(matches!(report.disposition, Disposition::Historical { .. }));
    assert!(report.sections[0]
        .freshness
        .reasons()
        .iter()
        .any(|r| matches!(r, Reason::HeadMoved { key, .. } if key == "policies/access")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_stale_required_section_blocks_a_current_document_and_a_stale_optional_one_is_labeled() {
    let root = scratch("sections");
    let store = open(&root, "ctl");
    let required = base(&store);
    publish(&store, "sources", "appendix", "a1", "appendix one");
    let optional = DependencyCertificate {
        subject: "appendix".into(),
        live_heads: vec![head_dep("sources/appendix", Some("a1"))],
        ..DependencyCertificate::default()
    };
    let candidate = doc(
        snap(&store).statement(),
        vec![("body", true, required), ("appendix", false, optional)],
    );
    let all_good = deliver(&store, &candidate, &options(NOW)).unwrap();
    assert!(all_good.freshness.is_current() && all_good.labeled_optional.is_empty());
    // Only the optional section goes stale: the whole stays current, labeled.
    publish(&store, "sources", "appendix", "a2", "appendix two");
    let labeled = deliver(&store, &candidate, &options(NOW)).unwrap();
    assert!(labeled.freshness.is_current());
    assert_eq!(labeled.labeled_optional, ["appendix"]);
    assert_eq!(labeled.disposition, Disposition::Current);
    // Now the required one goes stale too: no current whole document.
    publish(&store, "sources", "doc", "r2", "source two");
    let blocked = deliver(&store, &candidate, &options(NOW)).unwrap();
    assert!(matches!(blocked.freshness, Freshness::Stale(_)));
    assert!(matches!(
        blocked.disposition,
        Disposition::Historical { .. }
    ));
    // The worst *required* section decides: an expired required lease with a
    // stale optional section is unknown, not stale.
    let store2 = open(&scratch("sections2"), "ctl");
    publish(&store2, "sources", "mirror", "r1", "mirror");
    publish(&store2, "sources", "appendix", "a1", "appendix");
    let leased = DependencyCertificate {
        subject: "leased".into(),
        live_heads: vec![head_dep("sources/mirror", Some("r1"))],
        observations: vec![ObservationLease {
            source: "tracker".into(),
            last_digest: sha256_hex(b"x"),
            observed_at_commit: 1,
            valid_until: 500,
        }],
        ..DependencyCertificate::default()
    };
    let appendix = DependencyCertificate {
        subject: "appendix".into(),
        live_heads: vec![head_dep("sources/appendix", Some("a0-old"))],
        ..DependencyCertificate::default()
    };
    let mixed = doc(
        snap(&store2).statement(),
        vec![("leased", true, leased), ("appendix", false, appendix)],
    );
    let report = deliver(&store2, &mixed, &options(NOW)).unwrap();
    assert!(
        matches!(report.freshness, Freshness::Unknown(_)),
        "{:?}",
        report.freshness
    );
    assert_eq!(report.labeled_optional, ["appendix"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn coverage_is_separate_from_freshness_a_checkpoint_can_be_current_for_a_frozen_prefix() {
    let root = scratch("coverage");
    let store = open(&root, "ctl");
    let mut stream = CaptureStream::open(
        &store,
        StreamId::new("task-1").unwrap(),
        AdapterDeclaration {
            class: CaptureClass::Durable,
            payload_limit_bytes: 64,
            truncation: Truncation::Refuse,
            max_admission: 100,
        },
    )
    .unwrap();
    let event = |n: u64| EventInput {
        id: EventId {
            producer: ProducerId::new("agent").unwrap(),
            incarnation: 1,
            sequence: n,
        },
        source_time: n,
        payload: format!("event {n}").into_bytes(),
    };
    for n in 1..=10 {
        stream.capture(event(n)).unwrap();
    }
    publish(&store, "sources", "pin", "r1", "checkpoint inputs");
    let cert = DependencyCertificate {
        subject: "checkpoint".into(),
        live_heads: vec![head_dep("sources/pin", Some("r1"))],
        capture: Some(CaptureFrontier {
            stream: "task-1".into(),
            captured_through: 10,
        }),
        ..DependencyCertificate::default()
    };
    let candidate = doc(snap(&store).statement(), vec![("checkpoint", true, cert)]);
    // Four newer events arrive after the checkpoint froze its prefix.
    for n in 11..=14 {
        stream.capture(event(n)).unwrap();
    }
    let mut opts = options(NOW);
    opts.capture_frontiers = BTreeMap::from([("task-1".to_string(), stream.coverage().accepted)]);
    let report = deliver(&store, &candidate, &opts).unwrap();
    let coverage = report.coverage.expect("coverage is reported");
    assert_eq!((coverage.frozen_prefix, coverage.newer_events), (10, 4));
    // The new events are in the same namespace journal as everything else,
    // yet they did not make the checkpoint stale: it is valid for its prefix.
    assert!(report.freshness.is_current(), "{:?}", report.freshness);
    assert_eq!(report.disposition, Disposition::Current);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn historical_reads_return_retained_content_under_current_access_and_retention() {
    let root = scratch("historical");
    let store = open(&root, "ctl");
    publish(&store, "sources", "doc", "r1", "old content");
    publish(&store, "sources", "doc", "r2", "new content");
    let old = ObjectPath::revision("sources", "doc", "r1").unwrap();
    // The historical revision is readable while current policy allows it.
    let allow = |_: &ObjectPath| true;
    assert_eq!(
        historical_read(&store, &old, &allow).unwrap(),
        b"old content"
    );
    // Policy changes: having read it before gives no standing now.
    let revoked = |_: &ObjectPath| false;
    assert_eq!(
        historical_read(&store, &old, &revoked),
        Err(ReadError::Denied)
    );
    // The access decision sees which object is asked for.
    let only_new = |p: &ObjectPath| p.revision_id() == "r2";
    assert_eq!(
        historical_read(&store, &old, &only_new),
        Err(ReadError::Denied)
    );
    assert_eq!(
        historical_read(
            &store,
            &ObjectPath::revision("sources", "doc", "r2").unwrap(),
            &only_new
        )
        .unwrap(),
        b"new content"
    );
    // Retention: a purged revision is gone whatever access says.
    let tx = store.begin().unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: "purge-r1".into(),
                purge_markers: vec![store.path_marker(&old.relative())],
                ..CommitRequest::default()
            },
        )
        .unwrap();
    assert_eq!(
        historical_read(&store, &old, &allow),
        Err(ReadError::Purged)
    );
    assert_eq!(
        historical_read(
            &store,
            &ObjectPath::revision("sources", "doc", "r77").unwrap(),
            &allow
        ),
        Err(ReadError::NotRetained)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn revocation_applies_at_each_chunk_admission_and_delivered_bytes_are_not_recalled() {
    let bytes: Vec<u8> = (0..100u8).collect();
    let all = stream_chunks(&bytes, 10, &|_| true);
    assert_eq!(all.delivered, bytes);
    assert_eq!(all.revoked_at_chunk, None);
    // Access is withdrawn before chunk 4 is admitted.
    let cut = stream_chunks(&bytes, 10, &|i| i < 4);
    assert_eq!(cut.revoked_at_chunk, Some(4));
    assert_eq!(
        cut.delivered,
        bytes[..40].to_vec(),
        "chunks 0..3 had already been delivered"
    );
    // Withdrawn from the start: nothing leaves.
    let none = stream_chunks(&bytes, 10, &|_| false);
    assert_eq!((none.delivered.len(), none.revoked_at_chunk), (0, Some(0)));
    // The bound on exposure after revocation is one chunk.
    let late = stream_chunks(&bytes, 25, &|i| i < 2);
    assert_eq!(late.delivered.len(), 50);
}

#[test]
fn certificates_have_a_stable_digest_and_name_the_heads_they_depend_on() {
    let root = scratch("digest");
    let store = open(&root, "ctl");
    let cert = base(&store);
    assert_eq!(cert.digest(), cert.clone().digest());
    let mut changed = cert.clone();
    changed
        .live_heads
        .push(head_dep("sources/other", Some("r1")));
    assert_ne!(cert.digest(), changed.digest());
    let keys = depends_on(&cert);
    assert!(
        keys.contains("sources/doc")
            && keys.contains("policies/access")
            && keys.contains("templates/layout")
    );
    let _ = std::fs::remove_dir_all(&root);
}
