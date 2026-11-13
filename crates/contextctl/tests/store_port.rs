//! `contextctl-store-port`: pinning, retaining and refreshing go through the
//! [`ContextStore`] port (`docs/contextctl/architecture.md` §12.1), not through
//! the file store. The in-memory store below holds only maps and constructs no
//! `NamespaceStore`. The exported conformance function
//! (`contextctl::store::contract`, feature `store-contract`) runs against it and
//! against the file store, and a broken store proves the function can fail.
//! The change feed (`contextctl-change-feed-on-store-port`) runs over the
//! in-memory store end to end, and refuses a cursor issued to another
//! principal or scope.

use contextctl::changes::{snapshot_cursor, watch_changes, ChangeKind, Scope};
use contextctl::channel::ChannelError;
use contextctl::freshness::{historical_read, pin, validate, Freshness, FreshnessError};
use contextctl::maintained::{
    load_maintained, refresh_at, retain_maintained, Delta, MaintainedState, Missing, Outcome,
    Prerequisites, Selector,
};
use contextctl::purge::{self, PurgeSubject};
use contextctl::retrieval::{Caller, RevisionDoc};
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::contract::conformance;
use contextctl::store::{
    purge_marker, CommitAck, CommitRequest, CommitSummary, ContextStore, IdempotencyKey,
    NamespaceStore, ObjectPath, StoreError, StoreResult, StoreSnapshot,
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
    /// Purge markers a withdrawal committed, salted with [`SALT`].
    markers: BTreeSet<String>,
    /// What each commit changed, oldest first: the change feed's history.
    history: Vec<CommitSummary>,
}

/// The salt this store hashes purge markers with.
const SALT: &[u8] = b"memory-store-salt";

impl Inner {
    /// Whether a committed barrier withdrew the object at `relative`.
    fn withdrawn(&self, relative: &str) -> bool {
        self.markers.contains(&purge_marker(SALT, "p", relative))
    }

    /// The visible head of `key`: none once its revision is withdrawn.
    fn visible_head(&self, key: &str) -> Option<String> {
        let rev = self.heads.get(key)?;
        let (kind, id) = key.split_once('/')?;
        (!self.withdrawn(&format!("{kind}/{id}/revisions/{rev}.jsonl"))).then(|| rev.clone())
    }

    /// A saved result for `request`'s key: its replay, or a conflict.
    fn replay(&self, request: &CommitRequest) -> Option<StoreResult<CommitAck>> {
        let key = request.idempotency.as_ref()?;
        let (digest, ack) = self.saved.get(key)?;
        Some(if *digest == request.request_digest {
            Ok(CommitAck {
                replayed: true,
                ..ack.clone()
            })
        } else {
            Err(StoreError::IdempotencyConflict { key: key.clone() })
        })
    }
}

#[derive(Default)]
struct MemoryStore {
    inner: Mutex<Inner>,
}

impl ContextStore for MemoryStore {
    fn snapshot(&self) -> StoreResult<StoreSnapshot> {
        let s = self.inner.lock().unwrap();
        Ok(StoreSnapshot::new(
            "memory",
            s.seq,
            s.heads.clone(),
            s.objects
                .iter()
                .map(|(p, (d, _))| (p.clone(), d.clone()))
                .collect(),
        )
        .with_purge_markers(SALT.to_vec(), s.markers.clone()))
    }

    fn head(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(self.inner.lock().unwrap().visible_head(key))
    }

    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        let s = self.inner.lock().unwrap();
        if s.withdrawn(&path.relative()) {
            return Ok(None);
        }
        Ok(s.objects.get(&path.relative()).map(|(_, b)| b.clone()))
    }

    fn commit_withdrawal(&self, request: CommitRequest) -> StoreResult<CommitAck> {
        let mut s = self.inner.lock().unwrap();
        if let Some(replay) = s.replay(&request) {
            return replay;
        }
        s.seq += 1;
        s.markers.extend(request.purge_markers.iter().cloned());
        let summary = CommitSummary {
            commit_seq: s.seq,
            principal: request.principal.clone(),
            objects: vec![],
            heads: vec![],
            purge_markers: request.purge_markers.len(),
        };
        s.history.push(summary);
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

    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        let mut s = self.inner.lock().unwrap();
        if let Some(replay) = s.replay(&request) {
            return replay;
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
        let summary = CommitSummary {
            commit_seq: s.seq,
            principal: request.principal.clone(),
            objects: vec![path.relative()],
            heads: vec![(key.clone(), path.revision_id().to_string())],
            purge_markers: 0,
        };
        s.history.push(summary);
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

    fn salted_ref(&self, domain: &str, value: &str) -> StoreResult<String> {
        Ok(purge_marker(SALT, domain, value))
    }

    fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>> {
        let s = self.inner.lock().unwrap();
        Ok(s.history
            .iter()
            .filter(|c| c.commit_seq > after)
            .cloned()
            .collect())
    }
}

/// A store that accepts every commit whatever head the caller expected.
struct IgnoresExpectedHeads(MemoryStore);

impl ContextStore for IgnoresExpectedHeads {
    fn snapshot(&self) -> StoreResult<StoreSnapshot> {
        self.0.snapshot()
    }
    fn head(&self, key: &str) -> StoreResult<Option<String>> {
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
    fn commit_withdrawal(&self, request: CommitRequest) -> StoreResult<CommitAck> {
        self.0.commit_withdrawal(request)
    }
    fn salted_ref(&self, domain: &str, value: &str) -> StoreResult<String> {
        self.0.salted_ref(domain, value)
    }
    fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>> {
        self.0.changes_since(after)
    }
}

/// A store that acknowledges a withdrawal and advances its position but
/// installs no marker: everything the barrier withdrew stays readable.
struct IgnoresWithdrawal(MemoryStore);

impl ContextStore for IgnoresWithdrawal {
    fn snapshot(&self) -> StoreResult<StoreSnapshot> {
        self.0.snapshot()
    }
    fn head(&self, key: &str) -> StoreResult<Option<String>> {
        self.0.head(key)
    }
    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        self.0.read_object(path)
    }
    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        self.0.commit_object(path, bytes, request)
    }
    fn commit_withdrawal(&self, mut request: CommitRequest) -> StoreResult<CommitAck> {
        request.purge_markers.clear();
        self.0.commit_withdrawal(request)
    }
    fn salted_ref(&self, domain: &str, value: &str) -> StoreResult<String> {
        self.0.salted_ref(domain, value)
    }
    fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>> {
        self.0.changes_since(after)
    }
}

/// A store whose backend cannot be read: every read and every commit fails,
/// as a database that is down does.
struct Unreadable;

fn backend_down() -> StoreError {
    StoreError::Io(std::io::Error::other("backend unreachable"))
}

impl ContextStore for Unreadable {
    fn snapshot(&self) -> StoreResult<StoreSnapshot> {
        Err(backend_down())
    }
    fn head(&self, _key: &str) -> StoreResult<Option<String>> {
        Err(backend_down())
    }
    fn read_object(&self, _path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        Err(backend_down())
    }
    fn commit_object(
        &self,
        _path: ObjectPath,
        _bytes: &[u8],
        _request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        Err(backend_down())
    }
    fn commit_withdrawal(&self, _request: CommitRequest) -> StoreResult<CommitAck> {
        Err(backend_down())
    }
    fn salted_ref(&self, _domain: &str, _value: &str) -> StoreResult<String> {
        Err(backend_down())
    }
    fn changes_since(&self, _after: u64) -> StoreResult<Vec<CommitSummary>> {
        Err(backend_down())
    }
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
fn a_store_that_ignores_withdrawal_fails_the_conformance_function() {
    let broken = IgnoresWithdrawal(MemoryStore::default());
    let err = conformance(&broken, 1).unwrap_err();
    assert!(err.contains("withdrawn"), "{err}");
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
    let body = format!("{id}/r1");
    store
        .commit_object(
            ObjectPath::revision("sources", id, "r1").unwrap(),
            body.as_bytes(),
            CommitRequest {
                principal: "test".into(),
                request_digest: contextctl::sha256_hex(body.as_bytes()),
                result: json!({"id": id, "rev": "r1"}),
                ..CommitRequest::default()
            },
        )
        .unwrap();
}

#[test]
fn a_projection_is_retained_loaded_and_refreshed_on_the_in_memory_store() {
    let store = MemoryStore::default();
    publish(&store, "src-1");
    let digest = store
        .snapshot()
        .unwrap()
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
        store.head("projections/dossier").unwrap().as_deref(),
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
        store.head("projections/dossier").unwrap().as_deref(),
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
        .unwrap()
        .retained_digest("sources/src-1/revisions/r1.jsonl")
        .unwrap()
        .to_string();
    let head = maintained_head(digest);
    let first = as_pinned(&head.projection);
    retain_pinned(&store, &first, None, "alice").unwrap();
    publish(&store, "src-2");
    let snapshot = pin(&store, None).unwrap();
    let before = store.head("projections/dossier").unwrap();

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
    assert_eq!(store.head("projections/dossier").unwrap(), before);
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

#[test]
fn a_failed_store_read_is_an_error_never_an_absent_projection() {
    let store = Unreadable;
    let err = load_pinned(&store, "dossier").unwrap_err();
    assert!(
        matches!(err, LifecycleError::Store(StoreError::Io(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("backend unreachable"), "{err}");

    let digest = contextctl::sha256_hex(b"src-1/r1");
    let pinned = as_pinned(&maintained_head(digest).projection);
    let err = retain_pinned(&store, &pinned, None, "alice").unwrap_err();
    assert!(err.to_string().contains("backend unreachable"), "{err}");

    match pin(&store, None) {
        Err(FreshnessError::Store(why)) => assert!(why.contains("backend unreachable"), "{why}"),
        other => panic!("a failed snapshot read must be refused: {other:?}"),
    }
}

#[test]
fn the_conformance_function_reports_a_failed_read() {
    let err = conformance(&Unreadable, 1).unwrap_err();
    assert!(err.contains("backend unreachable"), "{err}");
}

// --- withdrawal and enabling on the in-memory store -------------------------

/// A source purged on the in-memory store withdraws the maintained head built
/// over it before the next read: the head, its object and its load are all
/// absent from the barrier commit on, and dependency checking over a snapshot
/// pinned from the same store reports the certificate stale.
#[test]
fn a_purge_withdraws_the_dependent_maintained_head_on_the_in_memory_store() {
    let store = MemoryStore::default();
    publish(&store, "src-1");
    let digest = store
        .snapshot()
        .unwrap()
        .retained_digest("sources/src-1/revisions/r1.jsonl")
        .unwrap()
        .to_string();
    let head = maintained_head(digest);

    // Refresh over the store certifies the head's selector dependency.
    publish(&store, "src-2");
    let snapshot = pin(&store, None).unwrap();
    let Outcome::Advanced { state: next, .. } = refresh_at(
        &enabled(),
        &template(),
        &head,
        Ok(&snapshot),
        &selectors(),
        &ctx(),
        &|d, s| summary_patch(&s.projection, d),
    )
    .unwrap() else {
        panic!("the refresh advances")
    };
    let cert = next
        .projection
        .certificate
        .clone()
        .expect("an examined refresh certifies the head");
    let retained = retain_maintained(&store, &next, None, "alice").unwrap();
    assert_eq!(
        load_maintained(&store, "dossier").unwrap().map(|h| h.state),
        Some(next.clone())
    );
    assert!(validate(&pin(&store, None).unwrap(), &cert, 0).is_current());

    // Purge src-1: the plan names the head, and the barrier withdraws it.
    let plan = purge::plan(
        &store,
        &PurgeSubject {
            source_id: "src-1".into(),
            artifact_digests: vec![],
        },
    )
    .unwrap();
    assert_eq!(
        plan.projections
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        ["dossier"]
    );
    let receipt = purge::withdraw(&store, &plan, "b-1", "purger", 1).unwrap();
    assert_eq!(receipt.withdrawn_projections, 1);

    // The very next read of every kind sees it gone.
    assert_eq!(load_maintained(&store, "dossier").unwrap(), None);
    assert_eq!(store.head("projections/dossier").unwrap(), None);
    let path = ObjectPath::revision("projections", "dossier", &retained.revision).unwrap();
    assert_eq!(store.read_object(&path).unwrap(), None);
    assert_eq!(store.head("sources/src-1").unwrap(), None);
    assert_eq!(store.head("sources/src-2").unwrap().as_deref(), Some("r1"));
    let after = pin(&store, None).unwrap();
    assert!(after.store().is_purged(&path.relative()));
    assert_eq!(after.head("projections/dossier"), None);
    assert!(
        matches!(validate(&after, &cert, 0), Freshness::Stale(_)),
        "dependency checking over the port sees the purge"
    );
}

/// A store that passes the extended contract sets both store prerequisites
/// truthfully, and only then does `enable` hand out the token.
#[test]
fn a_store_that_passes_the_contract_obtains_enabled() {
    let passes = |store: &dyn ContextStore| conformance(store, 1).is_ok();
    let honest = passes(&MemoryStore::default());
    assert!(honest);
    assert!(Prerequisites {
        dependency_checking: honest,
        immediate_withdrawal: honest,
        real_consumer: true,
    }
    .enable()
    .is_ok());

    let broken = passes(&IgnoresWithdrawal(MemoryStore::default()));
    assert!(!broken);
    assert_eq!(
        Prerequisites {
            dependency_checking: true,
            immediate_withdrawal: broken,
            real_consumer: true,
        }
        .enable()
        .unwrap_err(),
        vec![Missing::ImmediateWithdrawal]
    );
}

// --- the change feed over the port ---------------------------------------------

/// A plain note record visible to everyone, as `records/<id>/revisions/<rev>`.
fn note(id: &str, rev: &str, text: &str) -> RevisionDoc {
    use contextctl::schema::*;
    RevisionDoc {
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
            applicability: Applicability::default(),
            disclosure: Disclosure::default(),
            containment: Containment::default(),
            derivation: Derivation::default(),
            provenance: Provenance::default(),
            commit_position: 0,
        },
        kind: "note".into(),
        text: text.into(),
        relationships: vec![],
        metadata: BTreeMap::new(),
    }
}

/// Commit `doc` through the port, as a product's own publish path would.
fn publish_record(store: &dyn ContextStore, doc: &RevisionDoc) -> ObjectPath {
    let path = ObjectPath::revision(
        "records",
        doc.envelope.record_id.as_str(),
        doc.envelope.revision_id.as_str(),
    )
    .unwrap();
    let bytes = serde_json::to_vec(doc).unwrap();
    store
        .commit_object(
            path.clone(),
            &bytes,
            CommitRequest {
                principal: "author".into(),
                request_digest: contextctl::sha256_hex(&bytes),
                ..CommitRequest::default()
            },
        )
        .unwrap();
    path
}

fn reader(principal: &str) -> Caller {
    Caller {
        principal: principal.into(),
        audiences: BTreeSet::new(),
    }
}

fn ops() -> Scope {
    Scope {
        name: "ops".into(),
        kind: None,
    }
}

#[test]
fn the_change_feed_runs_end_to_end_over_the_in_memory_store() {
    let store = MemoryStore::default();
    let first = publish_record(&store, &note("first", "r1", "one"));
    let alice = reader("alice");

    // A snapshot cursor stands at the store's position, and nothing follows it yet.
    let (position, cursor) = snapshot_cursor(&store, &alice, &ops()).unwrap();
    assert_eq!(position, 1);
    assert!(watch_changes(&store, &alice, &ops(), &cursor, 10)
        .unwrap()
        .events
        .is_empty());

    // A commit after the cursor appears in the next watch, once.
    publish_record(&store, &note("second", "r1", "two"));
    let batch = watch_changes(&store, &alice, &ops(), &cursor, 10).unwrap();
    let seen: Vec<(&str, &str, ChangeKind, bool)> = batch
        .events
        .iter()
        .map(|e| (e.record.as_str(), e.revision.as_str(), e.kind, e.adopted))
        .collect();
    assert_eq!(seen, [("second", "r1", ChangeKind::Created, false)]);
    assert!(
        watch_changes(&store, &alice, &ops(), &batch.next_cursor, 10)
            .unwrap()
            .events
            .is_empty()
    );
    // Reconnecting with the old cursor sees the same event under the same identity.
    let again = watch_changes(&store, &alice, &ops(), &cursor, 10).unwrap();
    assert_eq!(again.events, batch.events);

    // A cursor issued to alice is refused for another principal and another scope.
    assert_eq!(
        watch_changes(&store, &reader("mallory"), &ops(), &cursor, 10),
        Err(ChannelError::CursorInvalid),
        "another principal's cursor is forged for this one"
    );
    let other_scope = Scope {
        name: "finance".into(),
        kind: None,
    };
    assert_eq!(
        watch_changes(&store, &alice, &other_scope, &cursor, 10),
        Err(ChannelError::CursorInvalid),
        "another scope's cursor is forged for this one"
    );
    // A tampered position is refused too.
    let mut tampered = cursor.clone().into_bytes();
    tampered[4] = if tampered[4] == b'0' { b'1' } else { b'0' };
    assert_eq!(
        watch_changes(
            &store,
            &alice,
            &ops(),
            &String::from_utf8(tampered).unwrap(),
            10
        ),
        Err(ChannelError::CursorInvalid)
    );

    // A historical read runs on the port as well.
    assert_eq!(
        historical_read(&store, &first, &|_: &ObjectPath| true).unwrap(),
        serde_json::to_vec(&note("first", "r1", "one")).unwrap()
    );
}

#[test]
fn a_store_that_cannot_read_fails_the_change_feed_instead_of_reporting_nothing() {
    let caller = reader("alice");
    assert!(matches!(
        snapshot_cursor(&Unreadable, &caller, &ops()),
        Err(ChannelError::Store(_))
    ));
    let store = MemoryStore::default();
    let (_, cursor) = snapshot_cursor(&store, &caller, &ops()).unwrap();
    assert!(matches!(
        watch_changes(&Unreadable, &caller, &ops(), &cursor, 10),
        Err(ChannelError::Store(_))
    ));
}
