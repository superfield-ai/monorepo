//! `ctx-maintained-projections` in flowd: the dispatcher refreshes maintained
//! heads from continuous capture through the independent coding adapter, keeps
//! curator work, reports failed retrieval instead of an empty input set, and a
//! paused dispatcher never lets an invalidated head read as current
//! (`docs/contextctl/architecture.md` §§5, 9.2, 13).

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use contextctl::coding::evidence::{
    record_failed_approach, revalidate_failed_approach, FailedApproach, Revalidation,
};
use contextctl::coding::scope::WorkspaceScope;
use contextctl::freshness::{DependencyCertificate, Freshness, HeadDependency, Reason};
use contextctl::maintained::{Delta, MaintainedState, Missing, Prerequisites, Selector};
use contextctl::purge::{commit_barrier, plan, Ledger, PurgeSubject};
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::sha256_hex;
use contextctl::store::{CommitRequest, NamespaceStore, ObjectPath};
use contextctl::template::*;
use forge_flowd::context_maintained::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-maintained-{name}-{}-{}",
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

fn open(name: &str) -> (PathBuf, NamespaceStore) {
    let dir = scratch(name);
    let store = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    (dir, store)
}

fn publish_source(store: &NamespaceStore, id: &str, rev: &str, body: &str) {
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision("sources", id, rev).unwrap(),
            body.as_bytes(),
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "test".into(),
                request_digest: sha256_hex(format!("sources/{id}/{rev}").as_bytes()),
                ..CommitRequest::default()
            },
        )
        .unwrap();
}

fn purge_source(store: &NamespaceStore, id: &str, barrier: &str) {
    let ledger = Ledger::open(store.root()).unwrap();
    let p = plan(
        store,
        &PurgeSubject {
            source_id: id.into(),
            artifact_digests: vec![],
        },
    )
    .unwrap();
    commit_barrier(store, &ledger, &p, barrier, "purger").unwrap();
}

fn scope() -> WorkspaceScope {
    WorkspaceScope {
        repository: "ctl".into(),
        branch: "main".into(),
        commit: "c1".into(),
        dirty_digest: None,
        dependencies: BTreeMap::from([("widgetlib".to_string(), "1.0.0".to_string())]),
    }
}

fn approach(id: &str, text: &str) -> FailedApproach {
    FailedApproach {
        id: id.into(),
        description: text.into(),
        relevant_dependencies: vec!["widgetlib".into()],
        evidence: None,
    }
}

fn template() -> TemplateDef {
    let section = |id: &str, kind: SectionKind, required: bool, editor: Option<&str>| SectionDef {
        id: id.into(),
        kind,
        required,
        editors: editor.into_iter().map(String::from).collect(),
        input_selector: None,
        applicability: Applicability::Always,
        rules: vec![],
        max_bytes: None,
        fixed: None,
    };
    let mut title = section("title", SectionKind::Literal, true, None);
    title.fixed = Some("Coding dossier".into());
    let mut summary = section("summary", SectionKind::Generated, true, Some("generator"));
    summary.input_selector = Some("advice".into());
    summary.rules = vec![Rule::NonEmpty];
    let notes = section("notes", SectionKind::Curated, false, Some("curator"));
    TemplateDef {
        id: "dossier".into(),
        revision: "t1".into(),
        sections: vec![title, summary, notes],
        invariants: vec![],
    }
}

fn selectors(max_members: u32) -> Vec<Selector> {
    vec![
        Selector {
            id: "failed-approaches".into(),
            revision: "v1".into(),
            kind: "records".into(),
            scope_prefix: "failed-".into(),
            max_members,
        },
        Selector {
            id: "runbooks".into(),
            revision: "v1".into(),
            kind: "sources".into(),
            scope_prefix: "runbook".into(),
            max_members,
        },
    ]
}

/// An empty maintained head: the template's fixed content, nothing generated.
fn draft() -> MaintainedState {
    let projection = assemble(
        &template(),
        "dossier",
        ProjectionLifecycle::Maintained,
        &|_: &str| None::<String>,
        &Context::default(),
    )
    .unwrap();
    MaintainedState {
        projection,
        inputs: BTreeMap::new(),
        covered_through: 0,
    }
}

/// The generator: list the live inputs, against the head it was given.
fn summary_patch(base: &ProjectionState, delta: &Delta) -> Patch {
    let listed: Vec<String> = delta.live.keys().cloned().collect();
    let text = if listed.is_empty() {
        "Inputs: none.".to_string()
    } else {
        format!("Inputs: {}.", listed.join(", "))
    };
    let op = match base.projection.sections.get("summary") {
        Some(old) => PatchOp::Replace {
            section: "summary".into(),
            content: text,
            base_digest: content_digest(old),
            inputs: vec![],
        },
        None => PatchOp::Add {
            section: "summary".into(),
            content: text,
            inputs: vec![],
        },
    };
    Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: base.projection.revision.clone(),
        base_policy: BasePolicy::TouchedSections,
        editor: "generator".into(),
        ops: vec![op],
        incorporates: BTreeSet::new(),
    }
}

fn generator(_id: &str, d: &Delta, s: &MaintainedState) -> Patch {
    summary_patch(&s.projection, d)
}

fn dispatcher(state: MaintainedState, max_members: u32) -> Dispatcher {
    let mut d = Dispatcher::new(prerequisites(Some("coding-harness"))).unwrap();
    d.register(
        template(),
        Context::default(),
        selectors(max_members),
        state,
    )
    .unwrap();
    d
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn read(d: &Dispatcher, store: &NamespaceStore) -> MaintainedRead {
    d.read(store, "dossier", 0).unwrap().unwrap()
}

#[test]
fn a_dispatcher_exists_only_with_every_prerequisite_and_a_real_consumer() {
    for consumer in [None, Some("workctl"), Some("  ")] {
        let err = Dispatcher::new(prerequisites(consumer)).err().unwrap();
        assert_eq!(err, vec![Missing::RealConsumer], "{consumer:?}");
    }
    let err = Dispatcher::new(Prerequisites {
        dependency_checking: false,
        immediate_withdrawal: false,
        real_consumer: true,
    })
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![Missing::DependencyChecking, Missing::ImmediateWithdrawal]
    );
    let mut d = Dispatcher::new(prerequisites(Some("coding-harness"))).unwrap();
    let mut pinned = draft();
    pinned.projection.projection.lifecycle = ProjectionLifecycle::Pinned;
    assert!(d
        .register(template(), Context::default(), selectors(10), pinned)
        .is_err());
}

#[test]
fn continuous_capture_refreshes_joins_edits_and_retractions_and_keeps_curator_work() {
    let (dir, store) = open("continuous");
    record_failed_approach(&store, &approach("x", "x fails"), &scope(), "harness").unwrap();
    record_failed_approach(&store, &approach("y", "y fails"), &scope(), "harness").unwrap();
    publish_source(&store, "runbook", "r1", "the runbook");
    let mut d = dispatcher(draft(), 10);

    let first = d.tick(&store, None, &generator);
    let RefreshStatus::Advanced { changes } = &first[0].1 else {
        panic!("{first:?}")
    };
    assert_eq!(
        changes.added,
        set(&["records/failed-x", "records/failed-y", "sources/runbook"])
    );
    assert_eq!(read(&d, &store).freshness, Freshness::Current);

    // The executor reads the head, then a curator edits the notes before the
    // executor's patch lands.
    let executor_saw = d.state("dossier").unwrap().clone();
    let notes = Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: executor_saw.projection.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: "curator".into(),
        ops: vec![PatchOp::Add {
            section: "notes".into(),
            content: "Keep widgetlib pinned.".into(),
            inputs: vec![],
        }],
        incorporates: BTreeSet::new(),
    };
    d.curate("dossier", &notes).unwrap();

    // Capture continues through the adapter: a join, an edit, a retraction.
    record_failed_approach(&store, &approach("z", "z fails"), &scope(), "harness").unwrap();
    revalidate_failed_approach(
        &store,
        &approach("x", "x fails"),
        &scope(),
        Revalidation::StillFails,
        "harness",
    )
    .unwrap();
    purge_source(&store, "runbook", "b-1");
    assert!(
        matches!(read(&d, &store).freshness, Freshness::Stale(_)),
        "a head behind its inputs is not current before the dispatcher runs"
    );

    let stale_base = executor_saw.projection.clone();
    let second = d.tick(&store, None, &|_, delta, _| {
        summary_patch(&stale_base, delta)
    });
    let RefreshStatus::Advanced { changes } = &second[0].1 else {
        panic!("{second:?}")
    };
    assert_eq!(changes.added, set(&["records/failed-z"]));
    assert_eq!(changes.edited, set(&["records/failed-x"]));
    assert_eq!(changes.retracted, set(&["sources/runbook"]));
    assert!(changes.removed.is_empty());

    let r = read(&d, &store);
    assert_eq!(r.freshness, Freshness::Current);
    let sections = &r.projection.sections;
    assert_eq!(sections["title"], "Coding dossier");
    assert_eq!(sections["notes"], "Keep widgetlib pinned.");
    assert_eq!(
        sections["summary"],
        "Inputs: records/failed-x, records/failed-y, records/failed-z."
    );
    let state = d.state("dossier").unwrap();
    assert!(!state.inputs.contains_key("sources/runbook"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_retrieval_keeps_content_and_coverage_while_empty_retrieval_advances() {
    let (dir, store) = open("empty-vs-failed");
    publish_source(&store, "runbook", "r1", "the runbook");
    let mut d = dispatcher(draft(), 10);
    d.tick(&store, None, &generator);
    let before = read(&d, &store);
    assert_eq!(
        before.projection.sections["summary"],
        "Inputs: sources/runbook."
    );

    // The store is behind what the caller was told was durable: failed.
    record_failed_approach(&store, &approach("x", "x fails"), &scope(), "harness").unwrap();
    let ahead = Some(store.head_commit_seq() + 100);
    let failed = d.tick(&store, ahead, &generator);
    assert!(
        matches!(failed[0].1, RefreshStatus::Failed { .. }),
        "{failed:?}"
    );
    let after = read(&d, &store);
    assert_eq!(
        after.projection, before.projection,
        "fixed and generated content kept"
    );
    assert_eq!(after.covered_through, before.covered_through);
    assert!(matches!(after.last_refresh, RefreshStatus::Failed { .. }));
    assert!(
        matches!(after.freshness, Freshness::Stale(_)),
        "a failed refresh never reads as current: {:?}",
        after.freshness
    );

    // A selector over its bound is a failure too, not an empty membership.
    let mut bounded = dispatcher(draft(), 0);
    let over = bounded.tick(&store, None, &generator);
    assert!(
        matches!(over[0].1, RefreshStatus::Failed { .. }),
        "{over:?}"
    );
    assert!(bounded.state("dossier").unwrap().inputs.is_empty());
    assert_eq!(bounded.state("dossier").unwrap().covered_through, 0);

    // A real empty retrieval is examined and advances coverage.
    let (dir2, empty_store) = open("empty");
    publish_source(&empty_store, "runbook", "r1", "the runbook");
    let mut e = dispatcher(draft(), 10);
    e.tick(&empty_store, None, &generator);
    purge_source(&empty_store, "runbook", "b-1");
    let out = e.tick(&empty_store, None, &generator);
    let RefreshStatus::Advanced { changes } = &out[0].1 else {
        panic!("{out:?}")
    };
    assert_eq!(changes.retracted, set(&["sources/runbook"]));
    let r = read(&e, &empty_store);
    assert_eq!(r.projection.sections["summary"], "Inputs: none.");
    assert_eq!(r.covered_through, empty_store.head_commit_seq());
    assert_eq!(r.freshness, Freshness::Current);

    // An unchanged examined window is a no-op that still advances coverage.
    publish_source(&empty_store, "unrelated", "r1", "not selected");
    let noop = e.tick(&empty_store, None, &generator);
    assert_eq!(
        noop[0].1,
        RefreshStatus::NoOp {
            covered_through: empty_store.head_commit_seq()
        }
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn an_ancestor_invalidated_while_the_dispatcher_is_paused_is_never_read_as_current() {
    let (dir, store) = open("paused");
    publish_source(&store, "upstream", "r1", "upstream brief");
    record_failed_approach(&store, &approach("x", "x fails"), &scope(), "harness").unwrap();
    let mut head = draft();
    head.projection.certificate = Some(DependencyCertificate {
        subject: "dossier".into(),
        ancestors: vec![DependencyCertificate {
            subject: "upstream-brief".into(),
            live_heads: vec![HeadDependency {
                key: "sources/upstream".into(),
                revision: Some("r1".into()),
            }],
            ..DependencyCertificate::default()
        }],
        ..DependencyCertificate::default()
    });
    let mut d = dispatcher(head, 10);
    d.tick(&store, None, &generator);
    let before = read(&d, &store);
    assert_eq!(before.freshness, Freshness::Current);

    d.pause();
    publish_source(&store, "upstream", "r2", "upstream brief, revised");
    let paused = read(&d, &store);
    let Freshness::Stale(reasons) = &paused.freshness else {
        panic!("{:?}", paused.freshness)
    };
    assert!(reasons.iter().any(|r| matches!(
        r,
        Reason::HeadMoved { subject, .. } if subject == "upstream-brief"
    )));
    assert_eq!(
        paused.projection, before.projection,
        "no fixed content lost"
    );
    assert!(
        d.tick(&store, None, &generator).is_empty(),
        "paused: no refresh"
    );
    assert_eq!(
        d.state("dossier").unwrap().covered_through,
        before.covered_through
    );

    // Resuming refreshes membership, which has not changed; the ancestor is
    // still invalid, so the head stays stale rather than becoming current.
    d.resume();
    let out = d.tick(&store, None, &generator);
    assert!(matches!(out[0].1, RefreshStatus::NoOp { .. }), "{out:?}");
    let resumed = read(&d, &store);
    assert!(matches!(resumed.freshness, Freshness::Stale(_)));
    assert_eq!(resumed.projection.sections["title"], "Coding dossier");
    assert_eq!(resumed.projection, before.projection);
    let _ = std::fs::remove_dir_all(&dir);
}
