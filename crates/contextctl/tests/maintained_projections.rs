//! `ctx-maintained-projections`: maintained heads refresh against membership
//! and content changes, keep curator work and pinned revisions, and never
//! treat failed retrieval as an empty successful input
//! (`docs/contextctl/architecture.md` §§5, 9.2, 13).

use contextctl::freshness::{pin, Freshness};
use contextctl::maintained::{
    harvest, refresh, refresh_at, serve, Delta, Harvest, MaintainedState, Missing, NotMaintained,
    Outcome, Prerequisites, Selector,
};
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::NamespaceStore;
use contextctl::template::*;
use std::collections::{BTreeMap, BTreeSet};

fn editors(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn section(id: &str, kind: SectionKind, required: bool) -> SectionDef {
    SectionDef {
        id: id.into(),
        kind,
        required,
        editors: BTreeSet::new(),
        input_selector: None,
        applicability: Applicability::Always,
        rules: vec![],
        max_bytes: None,
        fixed: None,
    }
}

fn digest_of(content: &str) -> String {
    content_digest(content)
}

fn template() -> TemplateDef {
    let mut title = section("title", SectionKind::Literal, true);
    title.fixed = Some("Feature dossier".into());
    let mut summary = section("summary", SectionKind::Generated, true);
    summary.editors = editors(&["generator"]);
    summary.input_selector = Some("recent-sources".into());
    summary.rules = vec![Rule::NonEmpty];
    let mut notes = section("notes", SectionKind::Curated, false);
    notes.editors = editors(&["curator"]);
    TemplateDef {
        id: "dossier".into(),
        revision: "t1".into(),
        sections: vec![title, summary, notes],
        invariants: vec![],
    }
}

fn ctx() -> Context {
    Context {
        attributes: BTreeMap::new(),
        inputs_present: BTreeSet::new(),
        selector_inputs: BTreeMap::from([(
            "recent-sources".to_string(),
            editors(&["src-1", "src-2", "src-3"]),
        )]),
    }
}

fn enabled() -> contextctl::maintained::Enabled {
    Prerequisites {
        dependency_checking: true,
        immediate_withdrawal: true,
        real_consumer: true,
    }
    .enable()
    .unwrap()
}

fn live(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(id, text)| (id.to_string(), digest_of(text)))
        .collect()
}

fn examined(pairs: &[(&str, &str)], window: u64) -> Harvest {
    Harvest::Examined {
        window,
        examined: true,
        live: live(pairs),
        retracted: BTreeSet::new(),
    }
}

/// A maintained head built the way the first refresh would build it.
fn head(lifecycle: ProjectionLifecycle) -> MaintainedState {
    let draft = assemble(
        &template(),
        "dossier",
        lifecycle,
        &|_: &str| None::<String>,
        &ctx(),
    )
    .unwrap();
    let p = Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: draft.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: "generator".into(),
        ops: vec![PatchOp::Add {
            section: "summary".into(),
            content: "Sources: src-1, src-2.".into(),
            inputs: vec![],
        }],
        incorporates: editors(&["src-1", "src-2"]),
    };
    let projection = apply(&template(), &draft, &p, &ctx()).unwrap();
    MaintainedState {
        projection,
        inputs: BTreeMap::from([
            ("src-1".to_string(), digest_of("alpha")),
            ("src-2".to_string(), digest_of("beta")),
        ]),
        covered_through: 0,
    }
}

fn maintained_head() -> MaintainedState {
    head(ProjectionLifecycle::Maintained)
}

/// The generator's patch: rewrite the summary against the head it read.
fn summary_patch(base: &ProjectionState, delta: &Delta, editor: &str) -> Patch {
    let text = format!(
        "Sources: {}.",
        delta.live.keys().cloned().collect::<Vec<_>>().join(", ")
    );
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
        editor: editor.into(),
        ops: vec![op],
        incorporates: BTreeSet::new(),
    }
}

#[test]
fn maintained_heads_need_every_prerequisite() {
    let none = Prerequisites {
        dependency_checking: false,
        immediate_withdrawal: false,
        real_consumer: false,
    };
    assert_eq!(
        none.enable().unwrap_err(),
        vec![
            Missing::DependencyChecking,
            Missing::ImmediateWithdrawal,
            Missing::RealConsumer
        ]
    );
    let no_consumer = Prerequisites {
        dependency_checking: true,
        immediate_withdrawal: true,
        real_consumer: false,
    };
    assert_eq!(
        no_consumer.enable().unwrap_err(),
        vec![Missing::RealConsumer]
    );
    assert!(Prerequisites {
        dependency_checking: true,
        immediate_withdrawal: true,
        real_consumer: true,
    }
    .enable()
    .is_ok());
}

#[test]
fn only_a_maintained_head_refreshes() {
    let pinned = head(ProjectionLifecycle::Pinned);
    let err = refresh(
        &enabled(),
        &template(),
        &pinned,
        &examined(&[("src-1", "alpha")], 1),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap_err();
    assert_eq!(err, NotMaintained(ProjectionLifecycle::Pinned));
}

#[test]
fn failed_retrieval_preserves_the_head_and_is_not_an_empty_input_set() {
    let state = maintained_head();
    let before = state.clone();
    let outcome = refresh(
        &enabled(),
        &template(),
        &state,
        &Harvest::Failed {
            reason: "provider timeout".into(),
        },
        &ctx(),
        &|_, _| panic!("a failed retrieval must not build a patch"),
    )
    .unwrap();
    assert!(
        matches!(outcome, Outcome::FailedRefresh { ref reason } if reason == "provider timeout")
    );
    assert_eq!(state, before, "the head and its evidence are untouched");

    // An examined, genuinely empty membership is a different answer: the
    // inputs it lost are removed from the head.
    let empty = refresh(
        &enabled(),
        &template(),
        &state,
        &examined(&[], 1),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap();
    match empty {
        Outcome::Advanced { changes, state } => {
            assert_eq!(
                changes.removed,
                BTreeSet::from(["src-1".to_string(), "src-2".to_string()])
            );
            assert!(state.inputs.is_empty());
        }
        other => panic!("an examined empty set must advance, got {other:?}"),
    }
}

#[test]
fn a_no_op_advances_coverage_only_with_an_examined_window() {
    let state = maintained_head();
    let unexamined = Harvest::Examined {
        window: 9,
        examined: false,
        live: live(&[("src-1", "alpha"), ("src-2", "beta")]),
        retracted: BTreeSet::new(),
    };
    match refresh(
        &enabled(),
        &template(),
        &state,
        &unexamined,
        &ctx(),
        &|_, _| panic!("a no-op builds no patch"),
    )
    .unwrap()
    {
        Outcome::NoOp(next) => assert_eq!(next.covered_through, 0),
        other => panic!("expected a no-op, got {other:?}"),
    }

    match refresh(
        &enabled(),
        &template(),
        &state,
        &examined(&[("src-1", "alpha"), ("src-2", "beta")], 7),
        &ctx(),
        &|_, _| panic!("a no-op builds no patch"),
    )
    .unwrap()
    {
        Outcome::NoOp(next) => {
            assert_eq!(next.covered_through, 7);
            assert_eq!(next.projection, state.projection, "content is unchanged");
        }
        other => panic!("expected a no-op, got {other:?}"),
    }
}

#[test]
fn a_membership_join_refreshes_with_unchanged_sources() {
    let state = maintained_head();
    // src-1 and src-2 are byte-identical; only the selector gained src-3.
    let outcome = refresh(
        &enabled(),
        &template(),
        &state,
        &examined(
            &[("src-1", "alpha"), ("src-2", "beta"), ("src-3", "gamma")],
            4,
        ),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap();
    match outcome {
        Outcome::Advanced {
            state: next,
            changes,
        } => {
            assert_eq!(changes.added, BTreeSet::from(["src-3".to_string()]));
            assert!(changes.edited.is_empty() && changes.removed.is_empty());
            assert_eq!(
                next.projection.projection.sections["summary"],
                "Sources: src-1, src-2, src-3."
            );
            assert_eq!(next.inputs.len(), 3);
            assert_eq!(next.covered_through, 4);
        }
        other => panic!("expected an advance, got {other:?}"),
    }
}

#[test]
fn edits_removals_and_retractions_are_all_refreshed() {
    let mut state = maintained_head();
    state.inputs.insert("src-3".to_string(), digest_of("gamma"));
    let harvest = Harvest::Examined {
        window: 5,
        examined: true,
        // src-1 edited, src-2 gone from membership, src-3 still listed but retracted.
        live: live(&[("src-1", "alpha v2"), ("src-3", "gamma")]),
        retracted: BTreeSet::from(["src-3".to_string()]),
    };
    let outcome = refresh(
        &enabled(),
        &template(),
        &state,
        &harvest,
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap();
    match outcome {
        Outcome::Advanced {
            state: next,
            changes,
        } => {
            assert_eq!(changes.edited, BTreeSet::from(["src-1".to_string()]));
            assert_eq!(changes.removed, BTreeSet::from(["src-2".to_string()]));
            assert_eq!(changes.retracted, BTreeSet::from(["src-3".to_string()]));
            assert_eq!(
                next.inputs,
                BTreeMap::from([("src-1".to_string(), digest_of("alpha v2"))]),
                "a retracted input is no longer evidence for the head"
            );
            assert_eq!(
                next.projection.projection.sections["summary"],
                "Sources: src-1."
            );
        }
        other => panic!("expected an advance, got {other:?}"),
    }
}

#[test]
fn a_refresh_keeps_curator_work_made_after_the_executor_read_the_head() {
    let base = maintained_head();
    // The curator writes a note after the executor read `base`.
    let curated = apply(
        &template(),
        &base.projection,
        &Patch {
            template_id: "dossier".into(),
            template_revision: "t1".into(),
            base_projection_revision: base.projection.projection.revision.clone(),
            base_policy: BasePolicy::ExactRevision,
            editor: "curator".into(),
            ops: vec![PatchOp::Add {
                section: "notes".into(),
                content: "Curator note: keep the beta source.".into(),
                inputs: vec![],
            }],
            incorporates: BTreeSet::new(),
        },
        &ctx(),
    )
    .unwrap();
    let mut with_notes = base.clone();
    with_notes.projection = curated.clone();

    // The executor's patch is built on `base`, the revision before the note.
    let outcome = refresh(
        &enabled(),
        &template(),
        &with_notes,
        &examined(&[("src-1", "alpha")], 2),
        &ctx(),
        &|d, _| summary_patch(&base.projection, d, "generator"),
    )
    .unwrap();
    match outcome {
        Outcome::Advanced { state: next, .. } => {
            assert_eq!(
                next.projection.projection.sections["notes"], "Curator note: keep the beta source.",
                "curator content survives byte for byte"
            );
            assert_eq!(
                next.projection.projection.sections["title"],
                "Feature dossier"
            );
        }
        other => panic!("expected an advance, got {other:?}"),
    }
}

#[test]
fn a_rejected_patch_changes_nothing_and_the_same_changes_are_seen_again() {
    let state = maintained_head();
    let harvest = examined(&[("src-1", "alpha")], 3);
    let outcome = refresh(
        &enabled(),
        &template(),
        &state,
        &harvest,
        &ctx(),
        &|d, s| {
            let mut p = summary_patch(&s.projection, d, "generator");
            // One bad operation poisons the whole candidate.
            p.ops.push(PatchOp::Add {
                section: "not-in-template".into(),
                content: "x".into(),
                inputs: vec![],
            });
            p
        },
    )
    .unwrap();
    let first = match outcome {
        Outcome::Rejected { changes, rejection } => {
            assert!(!rejection.reasons.is_empty());
            changes
        }
        other => panic!("expected a rejection, got {other:?}"),
    };
    assert_eq!(first.removed, BTreeSet::from(["src-2".to_string()]));

    // The head was not advanced, so the next good refresh still sees src-2 gone.
    match refresh(
        &enabled(),
        &template(),
        &state,
        &harvest,
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap()
    {
        Outcome::Advanced {
            changes,
            state: next,
        } => {
            assert_eq!(changes, first);
            assert_eq!(next.covered_through, 3);
        }
        other => panic!("expected an advance on retry, got {other:?}"),
    }
}

fn store(name: &str) -> (std::path::PathBuf, NamespaceStore) {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-maintained-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    (dir, s)
}

#[test]
fn refreshing_the_head_leaves_the_pinned_revision_addressable_and_unchanged() {
    let (dir, store) = store("pinned");
    let pinned = head(ProjectionLifecycle::Pinned);
    retain_pinned(&store, &pinned.projection, None, "test").unwrap();

    // The maintained head is built from the same content but is not retained.
    let mut maintained = pinned.projection.clone();
    maintained.projection.lifecycle = ProjectionLifecycle::Maintained;
    let state = MaintainedState {
        projection: maintained,
        inputs: BTreeMap::from([
            ("src-1".to_string(), digest_of("alpha")),
            ("src-2".to_string(), digest_of("beta")),
        ]),
        covered_through: 0,
    };
    let outcome = refresh(
        &enabled(),
        &template(),
        &state,
        &examined(&[("src-1", "alpha")], 1),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Advanced { .. }));
    assert_eq!(
        load_pinned(&store, "dossier").unwrap().unwrap(),
        pinned.projection,
        "the pinned revision is not overwritten by a maintained refresh"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn publish_source(store: &NamespaceStore, id: &str, rev: &str, body: &str) {
    use contextctl::store::{CommitRequest, ObjectPath};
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
                request_digest: contextctl::sha256_hex(format!("{id}/{rev}").as_bytes()),
                ..CommitRequest::default()
            },
        )
        .unwrap();
}

fn sources_selector(max_members: u32) -> Vec<Selector> {
    vec![Selector {
        id: "recent-sources".into(),
        revision: "v1".into(),
        kind: "sources".into(),
        scope_prefix: "src-".into(),
        max_members,
    }]
}

#[test]
fn harvest_reads_membership_from_the_store_and_reports_purged_inputs_as_retracted() {
    use contextctl::purge::{commit_barrier, plan, Ledger, PurgeSubject};
    let (dir, store) = store("harvest");
    publish_source(&store, "src-1", "r1", "alpha");
    publish_source(&store, "src-2", "r1", "beta");
    publish_source(&store, "other", "r1", "not selected");
    let snap = pin(&store, None).unwrap();
    let Harvest::Examined {
        live,
        retracted,
        window,
        examined,
    } = harvest(&snap, &sources_selector(10), &BTreeMap::new())
    else {
        panic!("examined")
    };
    assert!(examined);
    assert_eq!(window, snap.current_at());
    assert_eq!(
        live.keys().cloned().collect::<Vec<_>>(),
        ["sources/src-1", "sources/src-2"]
    );
    assert!(retracted.is_empty());

    let ledger = Ledger::open(store.root()).unwrap();
    let p = plan(
        &store,
        &PurgeSubject {
            source_id: "src-2".into(),
            artifact_digests: vec![],
        },
    )
    .unwrap();
    commit_barrier(&store, &ledger, &p, "b-1", "purger").unwrap();
    let Harvest::Examined {
        live: after,
        retracted,
        ..
    } = harvest(&pin(&store, None).unwrap(), &sources_selector(10), &live)
    else {
        panic!("examined")
    };
    assert_eq!(after.keys().cloned().collect::<Vec<_>>(), ["sources/src-1"]);
    assert_eq!(retracted, editors(&["sources/src-2"]));

    // Over its bound the selector cannot be evaluated: a failure, not empty.
    assert!(matches!(
        harvest(&pin(&store, None).unwrap(), &sources_selector(0), &after),
        Harvest::Failed { .. }
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_served_head_is_current_only_while_its_certificate_holds() {
    let (dir, store) = store("serve");
    publish_source(&store, "src-1", "r1", "alpha");
    let state = maintained_head();
    let snap = pin(&store, None).unwrap();
    assert!(
        matches!(serve(&snap, &state, 0).freshness, Freshness::Unavailable(_)),
        "a head with no certificate proves nothing"
    );
    let outcome = refresh_at(
        &enabled(),
        &template(),
        &state,
        Ok(&snap),
        &sources_selector(10),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap();
    let Outcome::Advanced { state: next, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(serve(&snap, &next, 0).freshness, Freshness::Current);
    publish_source(&store, "src-9", "r1", "new member");
    assert!(matches!(
        serve(&pin(&store, None).unwrap(), &next, 0).freshness,
        Freshness::Stale(_)
    ));

    // A failed retrieval leaves the certificate, so the head stays stale.
    let failed = refresh_at(
        &enabled(),
        &template(),
        &next,
        Err("index unavailable".into()),
        &sources_selector(10),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d, "generator"),
    )
    .unwrap();
    assert!(matches!(failed, Outcome::FailedRefresh { .. }));
    let _ = std::fs::remove_dir_all(&dir);
}
