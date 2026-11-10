//! `contextctl-store-port`: pinning, retaining and refreshing go through the
//! [`ContextStore`] port (`docs/contextctl/architecture.md` §12.1), not through
//! the file store. The in-memory store below holds only maps and constructs no
//! `NamespaceStore`. One conformance function runs against it and against the
//! file store, and a broken store proves the function can fail.

use contextctl::freshness::{pin, FreshnessError};
use contextctl::maintained::{
    refresh_at, Delta, MaintainedState, Outcome, Prerequisites, Selector,
};
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::{
    CommitAck, CommitRequest, ContextStore, IdempotencyKey, NamespaceStore, ObjectPath, StoreError,
    StoreResult, StoreSnapshot,
};
use contextctl::template::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

// --- an in-memory store ----------------------------------------------------

#[derive(Default)]
struct Inner {
    seq: u64,
    heads: BTreeMap<String, String>,
    /// relative path to (digest, bytes)
    objects: BTreeMap<String, (String, Vec<u8>)>,
    saved: BTreeMap<IdempotencyKey, (String, CommitAck)>,
}

#[derive(Default)]
struct MemoryStore {
    inner: Mutex<Inner>,
}

impl ContextStore for MemoryStore {
    fn snapshot(&self) -> StoreSnapshot {
        let s = self.inner.lock().unwrap();
        StoreSnapshot::new(
            "memory",
            s.seq,
            s.heads.clone(),
            s.objects
                .iter()
                .map(|(p, (d, _))| (p.clone(), d.clone()))
                .collect(),
        )
    }

    fn head(&self, key: &str) -> Option<String> {
        self.inner.lock().unwrap().heads.get(key).cloned()
    }

    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        let s = self.inner.lock().unwrap();
        Ok(s.objects.get(&path.relative()).map(|(_, b)| b.clone()))
    }

    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        let mut s = self.inner.lock().unwrap();
        if let Some(key) = &request.idempotency {
            if let Some((digest, ack)) = s.saved.get(key) {
                return if *digest == request.request_digest {
                    Ok(CommitAck {
                        replayed: true,
                        ..ack.clone()
                    })
                } else {
                    Err(StoreError::IdempotencyConflict { key: key.clone() })
                };
            }
        }
        let key = path.head_key();
        let actual = s.heads.get(&key).cloned();
        for (k, expected) in &request.expected_heads {
            let current = s.heads.get(k).cloned();
            if *expected != current {
                return Err(StoreError::ExpectedHeadMismatch {
                    key: k.clone(),
                    expected: expected.clone(),
                    actual: current,
                });
            }
        }
        let digest = contextctl::sha256_hex(bytes);
        if let Some((existing, _)) = s.objects.get(&path.relative()) {
            if *existing != digest {
                return Err(StoreError::ObjectExists {
                    path: path.relative(),
                });
            }
        }
        let _ = actual;
        s.seq += 1;
        s.heads.insert(key, path.revision_id().to_string());
        s.objects.insert(path.relative(), (digest, bytes.to_vec()));
        let ack = CommitAck {
            commit_seq: s.seq,
            result: request.result.clone(),
            replayed: false,
        };
        if let Some(k) = request.idempotency {
            s.saved.insert(k, (request.request_digest, ack.clone()));
        }
        Ok(ack)
    }
}

/// A store that accepts every commit whatever head the caller expected.
struct IgnoresExpectedHeads(MemoryStore);

impl ContextStore for IgnoresExpectedHeads {
    fn snapshot(&self) -> StoreSnapshot {
        self.0.snapshot()
    }
    fn head(&self, key: &str) -> Option<String> {
        self.0.head(key)
    }
    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        self.0.read_object(path)
    }
    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        mut request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        request.expected_heads.clear();
        self.0.commit_object(path, bytes, request)
    }
}

// --- the conformance function ---------------------------------------------

fn put(
    store: &dyn ContextStore,
    kind: &str,
    id: &str,
    rev: &str,
    expected: Option<Option<&str>>,
    key: Option<IdempotencyKey>,
) -> StoreResult<CommitAck> {
    let path = ObjectPath::revision(kind, id, rev).unwrap();
    let body = format!("{id}/{rev}");
    let mut expected_heads = BTreeMap::new();
    if let Some(e) = expected {
        expected_heads.insert(path.head_key(), e.map(String::from));
    }
    store.commit_object(
        path,
        body.as_bytes(),
        CommitRequest {
            principal: "conformance".into(),
            idempotency: key,
            request_digest: contextctl::sha256_hex(body.as_bytes()),
            expected_heads,
            result: json!({"id": id, "rev": rev}),
            ..CommitRequest::default()
        },
    )
}

/// The contract every backend passes. `epoch` is an idempotency epoch the
/// backend accepts. The first failed expectation is the error.
fn conformance(store: &dyn ContextStore, epoch: u64) -> Result<(), String> {
    fn check(ok: bool, what: &str) -> Result<(), String> {
        ok.then_some(()).ok_or_else(|| what.to_string())
    }
    let first = put(store, "sources", "a", "r1", Some(None), None).map_err(|e| e.to_string())?;
    check(!first.replayed, "a first commit is not a replay")?;
    check(
        store.head("sources/a").as_deref() == Some("r1"),
        "the head moves to the committed revision",
    )?;
    let obj = ObjectPath::revision("sources", "a", "r1").unwrap();
    check(
        store.read_object(&obj).map_err(|e| e.to_string())? == Some(b"a/r1".to_vec()),
        "the committed bytes read back",
    )?;
    check(
        store
            .read_object(&ObjectPath::revision("sources", "a", "r9").unwrap())
            .map_err(|e| e.to_string())?
            .is_none(),
        "an uncommitted revision reads as absent",
    )?;

    // A snapshot taken before a commit does not see it.
    let before = store.snapshot();
    put(store, "sources", "a", "r2", Some(Some("r1")), None).map_err(|e| e.to_string())?;
    check(
        before.head("sources/a") == Some("r1"),
        "a snapshot does not see a later commit",
    )?;
    check(
        before
            .retained_digest("sources/a/revisions/r2.jsonl")
            .is_none(),
        "a snapshot does not retain a later object",
    )?;
    let after = store.snapshot();
    check(
        after.head("sources/a") == Some("r2"),
        "a new snapshot sees it",
    )?;
    check(
        after.current_at > before.current_at,
        "a commit advances the position",
    )?;

    // A stale expected head is refused, and writes nothing.
    match put(store, "sources", "a", "r3", Some(Some("r1")), None) {
        Err(StoreError::ExpectedHeadMismatch { .. }) => {}
        other => return Err(format!("a stale expected head must be refused: {other:?}")),
    }
    check(
        store.head("sources/a").as_deref() == Some("r2"),
        "a refused commit leaves the head",
    )?;
    check(
        store.snapshot().current_at == after.current_at,
        "a refused commit does not advance the position",
    )?;
    // A head that must be absent is refused when it exists.
    check(
        put(store, "sources", "a", "r4", Some(None), None).is_err(),
        "an expected-absent head is refused when present",
    )?;

    // A replayed idempotency key returns the first result.
    let key = || {
        Some(IdempotencyKey {
            epoch,
            key: "once".into(),
        })
    };
    let one = put(store, "sources", "b", "r1", Some(None), key()).map_err(|e| e.to_string())?;
    let position = store.snapshot().current_at;
    let again = put(store, "sources", "b", "r1", Some(None), key()).map_err(|e| e.to_string())?;
    check(again.replayed, "a replayed key says so")?;
    check(
        again.commit_seq == one.commit_seq && again.result == one.result,
        "a replayed key returns the first result",
    )?;
    check(
        store.snapshot().current_at == position,
        "a replay writes nothing",
    )?;
    check(
        put(store, "sources", "b", "r2", Some(Some("r1")), key()).is_err(),
        "a reused key with a different request is a conflict",
    )?;
    Ok(())
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-port-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_file_store_passes_the_conformance_function() {
    let dir = scratch("conf-file");
    let store = NamespaceStore::open(&dir, &NamespaceId::new("conf").unwrap()).unwrap();
    let epoch = store.issue_epoch();
    conformance(&store, epoch).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_in_memory_store_passes_the_conformance_function() {
    conformance(&MemoryStore::default(), 1).unwrap();
}

#[test]
fn a_store_that_ignores_expected_heads_fails_the_conformance_function() {
    let broken = IgnoresExpectedHeads(MemoryStore::default());
    let err = conformance(&broken, 1).unwrap_err();
    assert!(err.contains("stale expected head"), "{err}");
}

// --- the library against the in-memory store -------------------------------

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

fn template() -> TemplateDef {
    let mut title = section("title", SectionKind::Literal, true);
    title.fixed = Some("Feature dossier".into());
    let mut summary = section("summary", SectionKind::Generated, true);
    summary.editors = ["generator".to_string()].into();
    summary.input_selector = Some("recent-sources".into());
    summary.rules = vec![Rule::NonEmpty];
    TemplateDef {
        id: "dossier".into(),
        revision: "t1".into(),
        sections: vec![title, summary],
        invariants: vec![],
    }
}

fn ctx() -> Context {
    Context {
        attributes: BTreeMap::new(),
        inputs_present: BTreeSet::new(),
        selector_inputs: BTreeMap::from([(
            "recent-sources".to_string(),
            ["sources/src-1".to_string()].into(),
        )]),
    }
}

fn selectors() -> Vec<Selector> {
    vec![Selector {
        id: "recent-sources".into(),
        revision: "v1".into(),
        kind: "sources".into(),
        scope_prefix: "src-".into(),
        max_members: 10,
    }]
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

/// A maintained head assembled from the template over one source.
fn maintained_head(source_digest: String) -> MaintainedState {
    let draft = assemble(
        &template(),
        "dossier",
        ProjectionLifecycle::Maintained,
        &|_: &str| None::<String>,
        &ctx(),
    )
    .unwrap();
    let patch = Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: draft.projection.revision.clone(),
        base_policy: BasePolicy::ExactRevision,
        editor: "generator".into(),
        ops: vec![PatchOp::Add {
            section: "summary".into(),
            content: "Sources: sources/src-1.".into(),
            inputs: vec![],
        }],
        incorporates: ["sources/src-1".to_string()].into(),
    };
    MaintainedState {
        projection: apply(&template(), &draft, &patch, &ctx()).unwrap(),
        inputs: BTreeMap::from([("sources/src-1".to_string(), source_digest)]),
        covered_through: 0,
    }
}

/// The retainable form of a maintained head: the same revision, pinned.
fn as_pinned(state: &ProjectionState) -> ProjectionState {
    let mut pinned = state.clone();
    pinned.projection.lifecycle = ProjectionLifecycle::Pinned;
    pinned
}

fn summary_patch(base: &ProjectionState, delta: &Delta) -> Patch {
    let text = format!(
        "Sources: {}.",
        delta.live.keys().cloned().collect::<Vec<_>>().join(", ")
    );
    Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: base.projection.revision.clone(),
        base_policy: BasePolicy::TouchedSections,
        editor: "generator".into(),
        ops: vec![PatchOp::Replace {
            section: "summary".into(),
            content: text,
            base_digest: content_digest(base.projection.sections.get("summary").unwrap()),
            inputs: vec![],
        }],
        incorporates: BTreeSet::new(),
    }
}

fn publish(store: &MemoryStore, id: &str) {
    put(store, "sources", id, "r1", None, None).unwrap();
}

#[test]
fn a_projection_is_retained_loaded_and_refreshed_on_the_in_memory_store() {
    let store = MemoryStore::default();
    publish(&store, "src-1");
    let digest = store
        .snapshot()
        .retained_digest("sources/src-1/revisions/r1.jsonl")
        .unwrap()
        .to_string();

    // Assemble, retain as a pinned revision, read it back equal.
    let head = maintained_head(digest);
    let first = as_pinned(&head.projection);
    assert!(load_pinned(&store, "dossier").unwrap().is_none());
    retain_pinned(&store, &first, None, "alice").unwrap();
    assert_eq!(load_pinned(&store, "dossier").unwrap(), Some(first.clone()));
    assert_eq!(
        store.head("projections/dossier").as_deref(),
        Some(first.projection.revision.as_str())
    );

    // A later retain against a stale head is refused.
    assert!(retain_pinned(&store, &first, Some("stale"), "alice").is_err());

    // A new source arrives. Pin a snapshot and refresh.
    publish(&store, "src-2");
    let snapshot = pin(&store, None).unwrap();
    let outcome = refresh_at(
        &enabled(),
        &template(),
        &head,
        Ok(&snapshot),
        &selectors(),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d),
    )
    .unwrap();
    let Outcome::Advanced { state: next, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert_ne!(
        next.projection.projection.revision,
        first.projection.revision
    );
    assert_eq!(next.covered_through, snapshot.current_at());

    // Retain the next revision: the store reports its head.
    let second = as_pinned(&next.projection);
    retain_pinned(
        &store,
        &second,
        Some(first.projection.revision.as_str()),
        "alice",
    )
    .unwrap();
    assert_eq!(
        store.head("projections/dossier").as_deref(),
        Some(second.projection.revision.as_str())
    );
    assert_eq!(load_pinned(&store, "dossier").unwrap(), Some(second));
}

#[test]
fn a_rejected_patch_leaves_the_in_memory_head_unchanged() {
    let store = MemoryStore::default();
    publish(&store, "src-1");
    let digest = store
        .snapshot()
        .retained_digest("sources/src-1/revisions/r1.jsonl")
        .unwrap()
        .to_string();
    let head = maintained_head(digest);
    let first = as_pinned(&head.projection);
    retain_pinned(&store, &first, None, "alice").unwrap();
    publish(&store, "src-2");
    let snapshot = pin(&store, None).unwrap();
    let before = store.head("projections/dossier");

    let outcome = refresh_at(
        &enabled(),
        &template(),
        &head,
        Ok(&snapshot),
        &selectors(),
        &ctx(),
        &|d, s| {
            // A patch against a section the template does not have.
            let mut p = summary_patch(&s.projection, d);
            p.ops = vec![PatchOp::Add {
                section: "no-such-section".into(),
                content: "x".into(),
                inputs: vec![],
            }];
            p
        },
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Rejected { .. }), "{outcome:?}");
    assert_eq!(store.head("projections/dossier"), before);
    assert_eq!(load_pinned(&store, "dossier").unwrap(), Some(first));
}

#[test]
fn a_read_behind_the_acknowledged_commit_is_refused_through_the_port() {
    let store = MemoryStore::default();
    publish(&store, "src-1");
    assert_eq!(pin(&store, Some(1)).unwrap().current_at(), 1);
    assert!(matches!(
        pin(&store, Some(2)),
        Err(FreshnessError::BehindAcknowledged {
            acknowledged: 2,
            current_at: 1
        })
    ));
}
