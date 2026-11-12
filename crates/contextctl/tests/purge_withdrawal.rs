//! `ctx-purge-withdrawal`: a purge commits one visibility barrier before it
//! acknowledges anything; from that commit every read path treats the purged
//! source, its revisions and everything derived from it as gone, with no
//! dispatcher, cache or index having to catch up, and a half-finished cleanup
//! can never make it readable again.

use contextctl::freshness::*;
use contextctl::purge::*;
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle};
use contextctl::sha256_hex;
use contextctl::store::*;
use contextctl::template::{
    apply, assemble, load_pinned, retain_pinned, Applicability, BasePolicy, Context, Patch,
    PatchOp, ProjectionState, SectionDef, TemplateDef,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-purge-{name}-{}-{}",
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

struct FailNth {
    point: FaultPoint,
    nth: usize,
    seen: AtomicUsize,
}

impl FaultHook for FailNth {
    fn at(&self, point: FaultPoint) -> std::io::Result<()> {
        if point == self.point && self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.nth {
            return Err(std::io::Error::other(format!(
                "injected crash at {point:?}"
            )));
        }
        Ok(())
    }
}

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

fn head(key: &str, rev: &str) -> HeadDependency {
    HeadDependency {
        key: key.into(),
        revision: Some(rev.into()),
    }
}

fn pinned_projection(
    store: &NamespaceStore,
    id: &str,
    body: &str,
    cert: DependencyCertificate,
) -> ProjectionState {
    let template = TemplateDef {
        id: "doc".into(),
        revision: "t1".into(),
        sections: vec![{
            let mut s = SectionDef {
                id: "body".into(),
                kind: contextctl::schema::SectionKind::Curated,
                required: true,
                editors: ["curator".to_string()].into(),
                input_selector: None,
                applicability: Applicability::Always,
                rules: vec![],
                max_bytes: None,
                fixed: None,
            };
            s.editors = ["curator".to_string()].into();
            s
        }],
        invariants: vec![],
    };
    let ctx = Context::default();
    let state = assemble(
        &template,
        id,
        ProjectionLifecycle::Pinned,
        &|_: &str| None::<String>,
        &ctx,
    )
    .unwrap();
    let patch = Patch {
        template_id: "doc".into(),
        template_revision: "t1".into(),
        base_projection_revision: state.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: "curator".into(),
        ops: vec![PatchOp::Add {
            section: "body".into(),
            content: body.into(),
            inputs: vec![],
        }],
        incorporates: BTreeSet::new(),
    };
    let state = apply(&template, &state, &patch, &ctx)
        .unwrap()
        .with_certificate(cert);
    retain_pinned(store, &state, None, "test").unwrap();
    state
}

struct World {
    dir: PathBuf,
    store: NamespaceStore,
    artifact: String,
}

fn world(name: &str) -> World {
    let dir = scratch(name);
    let store = NamespaceStore::open(&dir, &ns()).unwrap();
    publish(
        &store,
        "sources",
        "restricted-roadmap",
        "r1",
        "roadmap v1 SECRET",
    );
    publish(
        &store,
        "sources",
        "restricted-roadmap",
        "r2",
        "roadmap v2 SECRET",
    );
    publish(&store, "sources", "public-faq", "r1", "faq");
    // An artifact that belongs to the roadmap.
    let mut tx = store.begin().unwrap();
    let artifact = store
        .stage_artifact(&mut tx, b"roadmap attachment SECRET")
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "t".into(),
                request_digest: "art".into(),
                ..CommitRequest::default()
            },
        )
        .unwrap();
    // A briefing built from the roadmap, a digest built from the briefing, and
    // an unrelated page built from the FAQ.
    pinned_projection(
        &store,
        "briefing",
        "briefing quoting SECRET",
        DependencyCertificate {
            subject: "briefing".into(),
            live_heads: vec![head("sources/restricted-roadmap", "r2")],
            ..DependencyCertificate::default()
        },
    );
    let briefing_head = store.head("projections/briefing").unwrap();
    pinned_projection(
        &store,
        "weekly-digest",
        "digest of the briefing",
        DependencyCertificate {
            subject: "weekly-digest".into(),
            live_heads: vec![head("projections/briefing", &briefing_head)],
            ..DependencyCertificate::default()
        },
    );
    pinned_projection(
        &store,
        "faq-page",
        "the faq page",
        DependencyCertificate {
            subject: "faq-page".into(),
            live_heads: vec![head("sources/public-faq", "r1")],
            ..DependencyCertificate::default()
        },
    );
    World {
        dir,
        store,
        artifact: artifact.as_str().to_string(),
    }
}

fn subject(w: &World) -> PurgeSubject {
    PurgeSubject {
        source_id: "restricted-roadmap".into(),
        artifact_digests: vec![w.artifact.clone()],
    }
}

fn purge_now(w: &World, barrier: &str) -> BarrierReceipt {
    let ledger = Ledger::open(w.store.root()).unwrap();
    let plan = plan(&w.store, &subject(w)).unwrap();
    commit_barrier(&w.store, &ledger, &plan, barrier, "purger").unwrap()
}

#[test]
fn the_plan_finds_the_source_its_revisions_and_everything_derived_from_it_transitively() {
    let w = world("plan");
    let p = plan(&w.store, &subject(&w)).unwrap();
    assert_eq!(
        p.objects,
        [
            "sources/restricted-roadmap/revisions/r1.jsonl",
            "sources/restricted-roadmap/revisions/r2.jsonl"
        ]
    );
    let affected: Vec<&str> = p.projections.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(
        affected,
        ["briefing", "weekly-digest"],
        "the digest depends on the briefing, not the roadmap"
    );
    assert!(
        !affected.contains(&"faq-page"),
        "an unrelated projection is not withdrawn"
    );
    assert!(p.digests.contains(&sha256_hex(b"roadmap v1 SECRET")));
    assert!(p.digests.contains(&w.artifact));
    // A source that does not exist is the same answer as one the caller cannot see.
    let missing = PurgeSubject {
        source_id: "never-existed".into(),
        artifact_digests: vec![],
    };
    assert!(matches!(
        plan(&w.store, &missing),
        Err(PurgeError::NotFound)
    ));
    let invalid = PurgeSubject {
        source_id: "../etc".into(),
        artifact_digests: vec![],
    };
    assert!(matches!(
        plan(&w.store, &invalid),
        Err(PurgeError::NotFound)
    ));
}

#[test]
fn from_the_barrier_commit_every_read_path_treats_the_data_as_gone() {
    let w = world("barrier");
    let r1 = ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap();
    assert!(w.store.read_object(&r1).unwrap().is_some());
    let before = pin(&w.store, None).unwrap();
    let receipt = purge_now(&w, "b-1");
    assert_eq!(receipt.withdrawn_projections, 2);
    assert!(!receipt.replayed);
    assert_eq!(receipt.commit_seq, w.store.head_commit_seq());

    // Current and historical reads, the head listing, the snapshot and the
    // derived index: all as if it had never been there.
    assert_eq!(w.store.read_object(&r1).unwrap(), None);
    assert_eq!(
        w.store
            .read_object(&ObjectPath::revision("sources", "restricted-roadmap", "r2").unwrap())
            .unwrap(),
        None
    );
    assert_eq!(w.store.head("sources/restricted-roadmap"), None);
    assert!(!w.store.heads().contains_key("sources/restricted-roadmap"));
    assert!(!w.store.heads().contains_key("projections/briefing"));
    assert!(!w.store.heads().contains_key("projections/weekly-digest"));
    let after = pin(&w.store, None).unwrap();
    assert!(after.head("sources/restricted-roadmap").is_none());
    let derived = std::fs::read_to_string(w.store.root().join("derived/heads.jsonl")).unwrap();
    assert!(
        !derived.contains("restricted-roadmap") && !derived.contains("briefing"),
        "{derived}"
    );
    assert!(w
        .store
        .read_artifact(&contextctl::schema::Digest::new(w.artifact.clone()).unwrap())
        .unwrap()
        .is_none());
    assert_eq!(load_pinned(&w.store, "briefing").unwrap(), None);
    assert_eq!(load_pinned(&w.store, "weekly-digest").unwrap(), None);
    // What does not depend on the source is untouched.
    assert!(load_pinned(&w.store, "faq-page").unwrap().is_some());
    assert!(w.store.head("sources/public-faq").is_some());
    // A snapshot pinned before the barrier is a position, not a way around it.
    assert!(before.head("sources/restricted-roadmap").is_some());
    assert_eq!(w.store.read_object(&r1).unwrap(), None);
}

#[test]
fn freshness_notices_at_once_with_no_dispatcher_involved() {
    let w = world("freshness");
    let cert = DependencyCertificate {
        subject: "reader".into(),
        exact: vec![ExactRevision {
            kind: "sources".into(),
            id: "restricted-roadmap".into(),
            revision: "r2".into(),
            digest: sha256_hex(b"roadmap v2 SECRET"),
        }],
        live_heads: vec![head("sources/restricted-roadmap", "r2")],
        ..DependencyCertificate::default()
    };
    assert_eq!(
        validate(&pin(&w.store, None).unwrap(), &cert, 0),
        Freshness::Current
    );
    purge_now(&w, "b-1");
    let v = validate(&pin(&w.store, None).unwrap(), &cert, 0);
    let Freshness::Stale(reasons) = &v else {
        panic!("{v:?}")
    };
    assert!(
        reasons
            .iter()
            .any(|r| matches!(r, Reason::RevisionPurged { .. })),
        "{reasons:?}"
    );
    // A selector over the source's scope no longer includes it.
    let sel_cert = |digest: String| DependencyCertificate {
        subject: "index".into(),
        selectors: vec![SelectorDependency {
            selector_id: "roadmaps".into(),
            selector_revision: "v1".into(),
            kind: "sources".into(),
            scope_prefix: "restricted-".into(),
            membership_digest: digest,
            max_members: 10,
        }],
        ..DependencyCertificate::default()
    };
    let w2 = world("freshness-selector");
    let before = membership_digest(
        pin(&w2.store, None).unwrap().store(),
        "sources",
        "restricted-",
        10,
    )
    .unwrap();
    assert_eq!(
        validate(&pin(&w2.store, None).unwrap(), &sel_cert(before.clone()), 0),
        Freshness::Current
    );
    purge_now(&w2, "b-2");
    assert!(matches!(
        validate(&pin(&w2.store, None).unwrap(), &sel_cert(before), 0),
        Freshness::Stale(_)
    ));
}

#[test]
fn historical_replay_and_streamed_chunks_stop_at_the_barrier_and_follow_current_access() {
    let w = world("replay");
    let r1 = ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap();
    let allow = |_: &ObjectPath| true;
    assert_eq!(
        historical_read(&w.store, &r1, &allow).unwrap(),
        b"roadmap v1 SECRET"
    );
    // A stream is under way when the purge lands: the next chunk is refused.
    let bytes = historical_read(&w.store, &r1, &allow).unwrap();
    let purge_after_chunk = AtomicUsize::new(0);
    let admit = chunk_admission(&w.store, &r1, &allow);
    let outcome = stream_chunks(&bytes, 4, &|i| {
        if i == 2 {
            purge_now(&w, "b-1");
            purge_after_chunk.store(1, Ordering::SeqCst);
        }
        admit(i)
    });
    assert_eq!(purge_after_chunk.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.revoked_at_chunk, Some(2));
    assert_eq!(
        outcome.delivered,
        bytes[..8].to_vec(),
        "chunks admitted before the barrier were delivered"
    );
    // Replay of the purged revision is gone, whatever access says.
    assert_eq!(
        historical_read(&w.store, &r1, &allow),
        Err(ReadError::Purged)
    );
    // And revocation of access alone, without any purge, stops the stream too.
    let faq = ObjectPath::revision("sources", "public-faq", "r1").unwrap();
    let revoked = AtomicUsize::new(0);
    let access = |_: &ObjectPath| revoked.load(Ordering::SeqCst) == 0;
    let admit = chunk_admission(&w.store, &faq, &access);
    let out = stream_chunks(b"abcdefgh", 2, &|i| {
        if i == 1 {
            revoked.store(1, Ordering::SeqCst);
        }
        admit(i)
    });
    assert_eq!(out.revoked_at_chunk, Some(1));
    assert_eq!(out.delivered, b"ab");
}

#[test]
fn the_barrier_is_idempotent_and_a_crash_either_side_of_it_leaves_one_clear_state() {
    let dir = scratch("crash");
    let faults = |point, nth| {
        NamespaceStore::open_with(
            &dir,
            &ns(),
            Arc::new(FailNth {
                point,
                nth,
                seen: AtomicUsize::new(0),
            }),
            Limits::default(),
        )
        .unwrap()
    };
    // Seed with a plain store, then reopen with faults.
    {
        let s = NamespaceStore::open(&dir, &ns()).unwrap();
        publish(&s, "sources", "restricted-roadmap", "r1", "roadmap SECRET");
    }
    let subject = PurgeSubject {
        source_id: "restricted-roadmap".into(),
        artifact_digests: vec![],
    };
    let r1 = ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap();

    // Crash before the barrier is durable: nothing was withdrawn, and the
    // ledger says the purge was planned but has no barrier.
    {
        let store = faults(FaultPoint::BeforeJournalAppend, 1);
        let ledger = Ledger::open(store.root()).unwrap();
        let p = plan(&store, &subject).unwrap();
        assert!(commit_barrier(&store, &ledger, &p, "b-1", "purger").is_err());
        assert!(
            store.read_object(&r1).unwrap().is_some(),
            "not acknowledged, not withdrawn"
        );
        let pending = ledger.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].barrier_commit, None);
    }
    // Crash after the barrier is durable but before the caller hears.
    {
        let store = faults(FaultPoint::BeforeAck, 1);
        let ledger = Ledger::open(store.root()).unwrap();
        let p = plan(&store, &subject).unwrap();
        assert!(commit_barrier(&store, &ledger, &p, "b-1", "purger").is_err());
        assert_eq!(
            store.read_object(&r1).unwrap(),
            None,
            "the barrier is durable, so the data is gone"
        );
    }
    // Restart: still withdrawn, and the retry replays the same commit.
    let store = NamespaceStore::open(&dir, &ns()).unwrap();
    assert_eq!(store.read_object(&r1).unwrap(), None);
    assert_eq!(store.head("sources/restricted-roadmap"), None);
    let before = store.head_commit_seq();
    // The plan is empty now (the source is not visible), so retry from the
    // remembered plan shape: the barrier id is what makes it idempotent.
    let ledger = Ledger::open(store.root()).unwrap();
    let again = commit_barrier(
        &store,
        &ledger,
        &PurgePlan {
            source_ref: store.salted_ref("s", "source:restricted-roadmap"),
            objects: vec!["sources/restricted-roadmap/revisions/r1.jsonl".into()],
            digests: vec![],
            artifacts: vec![],
            projections: vec![],
        },
        "b-1",
        "purger",
    )
    .unwrap();
    assert!(again.replayed);
    assert_eq!(again.commit_seq, before);
    assert_eq!(store.head_commit_seq(), before, "no second commit");
    // A second plan for the same, already-gone source finds nothing to do.
    assert!(matches!(plan(&store, &subject), Err(PurgeError::NotFound)));
}

#[test]
fn physical_cleanup_progress_is_durable_visible_and_cannot_resurrect_anything() {
    let w = world("cleanup");
    let ledger = Ledger::open(w.store.root()).unwrap();
    let r1_path = w
        .store
        .root()
        .join("sources/restricted-roadmap/revisions/r1.jsonl");
    let artifact_path = w.store.root().join("artifacts").join(&w.artifact);
    assert!(r1_path.exists() && artifact_path.exists());
    purge_now(&w, "b-1");
    // Barrier done, nothing erased yet: pending cleanup is visible, the files
    // are still on disk, and none of it is readable.
    let pending = w.store.pending_erasures();
    assert!(
        pending.objects >= 4 && pending.artifacts == 1,
        "{pending:?}"
    );
    assert!(r1_path.exists());
    let progress = ledger.pending();
    assert_eq!(progress.len(), 1);
    assert!(progress[0].barrier_commit.is_some() && !progress[0].done);
    assert!(progress[0].planned_projections == 2 && progress[0].objects_erased == 0);
    assert_eq!(
        w.store
            .read_object(&ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap())
            .unwrap(),
        None
    );

    // A crash part-way through cleanup: one file is gone, the rest remain.
    std::fs::remove_file(&r1_path).unwrap();
    let dir = w.dir.clone();
    let artifact = w.artifact.clone();
    drop(w);
    let store = NamespaceStore::open(&dir, &ns()).unwrap();
    let ledger = Ledger::open(store.root()).unwrap();
    assert!(
        store.pending_erasures().objects > 0,
        "the rest of the cleanup is still owed and visible"
    );
    assert_eq!(ledger.pending().len(), 1);
    assert_eq!(
        store
            .read_object(&ObjectPath::revision("sources", "restricted-roadmap", "r2").unwrap())
            .unwrap(),
        None,
        "a half-finished cleanup readmits nothing"
    );
    assert_eq!(store.head("sources/restricted-roadmap"), None);
    // Finishing the cleanup removes what is left, only what has a marker.
    let report = erase(&store, &ledger, "b-1").unwrap();
    assert!(report.objects >= 3 && report.artifacts == 1, "{report:?}");
    assert!(!store.root().join("artifacts").join(&artifact).exists());
    assert!(
        store
            .root()
            .join("sources/public-faq/revisions/r1.jsonl")
            .exists(),
        "unrelated data is never touched"
    );
    assert!(
        !store.root().join("sources/restricted-roadmap").exists(),
        "even the emptied directories that carried the name are gone"
    );
    assert!(finish_if_clean(&store, &ledger, "b-1").unwrap());
    assert!(ledger.pending().is_empty());
    let done = &ledger.progress()[0];
    assert!(done.done && done.objects_erased >= 3 && done.artifacts_erased == 1);
    // Erasing again is a no-op.
    assert_eq!(
        erase(&store, &ledger, "b-1").unwrap(),
        EraseReport::default()
    );
}

#[test]
fn nothing_retained_by_the_barrier_or_its_ledger_names_what_was_purged() {
    let w = world("side-channels");
    let secret_digest = sha256_hex(b"roadmap v1 SECRET");
    purge_now(&w, "b-1");
    let root = w.store.root();
    let ledger_text = std::fs::read_to_string(root.join("purge/ledger.jsonl")).unwrap();
    for needle in [
        "restricted-roadmap",
        "briefing",
        "weekly-digest",
        &secret_digest,
        &w.artifact,
    ] {
        assert!(
            !ledger_text.contains(needle),
            "the ledger names {needle}: {ledger_text}"
        );
    }
    // The barrier's own journal record: the last line of the newest segment.
    let segments: Vec<_> = std::fs::read_dir(root.join("events/commits"))
        .unwrap()
        .flatten()
        .collect();
    let newest = segments.iter().map(|e| e.path()).max().unwrap();
    let text = std::fs::read_to_string(newest).unwrap();
    let barrier_line = text
        .lines()
        .rfind(|l| l.contains("purge-barrier"))
        .expect("the barrier record");
    for needle in [
        "restricted-roadmap",
        "weekly-digest",
        &secret_digest,
        &w.artifact,
    ] {
        assert!(
            !barrier_line.contains(needle),
            "the barrier record names {needle}: {barrier_line}"
        );
    }
    assert!(barrier_line.contains("purge_markers"));
    // The markers are salted: another namespace's marker for the same path differs.
    let other_dir = scratch("side-channels-other");
    let other = NamespaceStore::open(&other_dir, &NamespaceId::new("other").unwrap()).unwrap();
    let path = "sources/restricted-roadmap/revisions/r1.jsonl";
    assert_ne!(w.store.path_marker(path), other.path_marker(path));
    assert!(
        !w.store
            .path_marker(path)
            .contains(&sha256_hex(path.as_bytes())),
        "not a bare hash of the path"
    );
    assert_eq!(std::fs::read(root.join("purge.salt")).unwrap().len(), 32);
}

#[test]
fn the_withdrawal_survives_a_restart_and_a_snapshot_rotation() {
    let w = world("restart");
    purge_now(&w, "b-1");
    w.store.rotate().unwrap();
    let dir = w.dir.clone();
    drop(w);
    let store = NamespaceStore::open(&dir, &ns()).unwrap();
    let r2 = ObjectPath::revision("sources", "restricted-roadmap", "r2").unwrap();
    assert_eq!(store.read_object(&r2).unwrap(), None);
    assert_eq!(store.head("sources/restricted-roadmap"), None);
    assert!(store.snapshot().is_purged(&r2.relative()));
    assert_eq!(load_pinned(&store, "briefing").unwrap(), None);
    assert!(load_pinned(&store, "faq-page").unwrap().is_some());
}

#[test]
fn a_projection_without_a_certificate_is_not_withdrawn_because_nothing_says_it_depends_on_the_source(
) {
    // The honest limit of the plan: dependency comes from the certificate. A
    // projection that records none cannot be proven to derive from the source.
    let dir = scratch("no-cert");
    let store = NamespaceStore::open(&dir, &ns()).unwrap();
    publish(&store, "sources", "restricted-roadmap", "r1", "x");
    let state = pinned_projection(
        &store,
        "plain",
        "no certificate",
        DependencyCertificate::default(),
    );
    let mut without = state.clone();
    without.certificate = None;
    let p = plan(
        &store,
        &PurgeSubject {
            source_id: "restricted-roadmap".into(),
            artifact_digests: vec![],
        },
    )
    .unwrap();
    assert!(p.projections.iter().all(|a| a.id != "plain"));
    let _ = BTreeMap::<String, String>::new();
}

#[test]
fn a_retained_maintained_head_built_from_the_source_is_withdrawn_like_a_pinned_one() {
    use contextctl::maintained::{load_maintained, retain_maintained, MaintainedState};
    let w = world("maintained");
    // The same content as a pinned briefing, retained as a maintained head
    // with its input evidence.
    let mut projection = pinned_projection(
        &w.store,
        "roadmap-notes",
        "notes quoting SECRET",
        DependencyCertificate {
            subject: "roadmap-notes".into(),
            live_heads: vec![head("sources/restricted-roadmap", "r2")],
            ..DependencyCertificate::default()
        },
    );
    projection.projection.lifecycle = ProjectionLifecycle::Maintained;
    let pinned_head = w.store.head("projections/roadmap-notes").unwrap();
    let state = MaintainedState {
        projection,
        inputs: BTreeMap::from([(
            "sources/restricted-roadmap".to_string(),
            sha256_hex(b"roadmap v2 SECRET"),
        )]),
        covered_through: 3,
    };
    retain_maintained(&w.store, &state, Some(&pinned_head), "test").unwrap();
    assert!(load_maintained(&w.store, "roadmap-notes")
        .unwrap()
        .is_some());

    let p = plan(&w.store, &subject(&w)).unwrap();
    assert!(
        p.projections.iter().any(|a| a.id == "roadmap-notes"),
        "purge planning reads a maintained head's certificate"
    );
    purge_now(&w, "b-maintained");
    assert_eq!(load_maintained(&w.store, "roadmap-notes").unwrap(), None);
    assert!(!w.store.heads().contains_key("projections/roadmap-notes"));
    let _ = std::fs::remove_dir_all(&w.dir);
}
