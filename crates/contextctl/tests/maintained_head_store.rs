//! `contextctl-maintained-head-pinned-on-store-port`: a maintained head is
//! retained and loaded through [`ContextStore`] whole, with its input evidence
//! and `covered_through`, under an expected-head commit
//! (`docs/contextctl/architecture.md` §12.1). A refresh after a restart sees
//! exactly what a refresh without one sees. A record `retain_pinned` wrote has
//! no input evidence and is refused by name.

use contextctl::maintained::{
    load_maintained, refresh, retain_maintained, Delta, Harvest, MaintainedState, Outcome,
    Prerequisites, StoredHead,
};
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::{
    CommitAck, CommitRequest, CommitSummary, ContextStore, IdempotencyKey, NamespaceStore,
    ObjectPath, StoreError, StoreResult, StoreSnapshot,
};
use contextctl::template::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

// --- an in-memory store that outlives its handles ----------------------------

#[derive(Default)]
struct Inner {
    seq: u64,
    heads: BTreeMap<String, String>,
    /// relative path to (digest, bytes)
    objects: BTreeMap<String, (String, Vec<u8>)>,
    saved: BTreeMap<IdempotencyKey, (String, CommitAck)>,
}

/// The backing a product's database stands for: it survives every handle.
type Backing = Arc<Mutex<Inner>>;

/// One open handle on the backing. Dropping it is a process exit.
struct MemoryStore {
    inner: Backing,
}

impl MemoryStore {
    fn open(backing: &Backing) -> Self {
        MemoryStore {
            inner: Arc::clone(backing),
        }
    }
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
        ))
    }

    fn head(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(self.inner.lock().unwrap().heads.get(key).cloned())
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
        s.seq += 1;
        s.heads
            .insert(path.head_key(), path.revision_id().to_string());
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

    /// This store holds heads for the round trip only. It never purges, so it
    /// refuses a withdrawal rather than acknowledge one it would not enforce.
    fn commit_withdrawal(&self, _request: CommitRequest) -> StoreResult<CommitAck> {
        Err(StoreError::Io(std::io::Error::other(
            "this test store does not withdraw",
        )))
    }

    /// This store keeps no change feed: it refuses rather than issue
    /// unsalted cursors or an empty history.
    fn salted_ref(&self, _domain: &str, _value: &str) -> StoreResult<String> {
        Err(StoreError::Io(std::io::Error::other(
            "this test store keeps no change feed",
        )))
    }

    fn changes_since(&self, _after: u64) -> StoreResult<Vec<CommitSummary>> {
        Err(StoreError::Io(std::io::Error::other(
            "this test store keeps no change feed",
        )))
    }
}

// --- the file store, reopened from its directory ------------------------------

struct FileDir(PathBuf);

impl FileDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "contextctl-maintained-head-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        FileDir(dir)
    }

    fn open(&self) -> NamespaceStore {
        NamespaceStore::open(&self.0, &NamespaceId::new("ctl").unwrap()).unwrap()
    }
}

impl Drop for FileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// --- a maintained head ---------------------------------------------------------

fn names(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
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

fn template() -> TemplateDef {
    let mut title = section("title", SectionKind::Literal, true);
    title.fixed = Some("Feature dossier".into());
    let mut summary = section("summary", SectionKind::Generated, true);
    summary.editors = names(&["generator"]);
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
            names(&["src-1", "src-2", "src-3"]),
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

fn examined(pairs: &[(&str, &str)], window: u64) -> Harvest {
    Harvest::Examined {
        window,
        examined: true,
        live: pairs
            .iter()
            .map(|(id, text)| (id.to_string(), content_digest(text)))
            .collect(),
        retracted: BTreeSet::new(),
    }
}

fn summary_patch(base: &ProjectionState, delta: &Delta) -> Patch {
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
        editor: "generator".into(),
        ops: vec![op],
        incorporates: BTreeSet::new(),
    }
}

/// A head with two inputs and coverage past the windows the tests examine, so
/// a head that lost `covered_through` ends a refresh with a different value.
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
        incorporates: names(&["src-1", "src-2"]),
    };
    MaintainedState {
        projection: apply(&template(), &draft, &p, &ctx()).unwrap(),
        inputs: BTreeMap::from([
            ("src-1".to_string(), content_digest("alpha")),
            ("src-2".to_string(), content_digest("beta")),
        ]),
        covered_through: 9,
    }
}

fn advance(state: &MaintainedState, harvest: &Harvest) -> (MaintainedState, BTreeSet<String>) {
    match refresh(&enabled(), &template(), state, harvest, &ctx(), &|d, s| {
        summary_patch(&s.projection, d)
    })
    .unwrap()
    {
        Outcome::Advanced { state, changes } => {
            let mut all = BTreeSet::new();
            for (tag, ids) in [
                ("added", &changes.added),
                ("edited", &changes.edited),
                ("removed", &changes.removed),
                ("retracted", &changes.retracted),
            ] {
                all.extend(ids.iter().map(|id| format!("{tag}:{id}")));
            }
            (state, all)
        }
        other => panic!("expected an advance, got {other:?}"),
    }
}

// --- round trip -----------------------------------------------------------------

fn round_trips<S: ContextStore>(store: &S) {
    assert_eq!(load_maintained(store, "dossier").unwrap(), None);
    let first = head(ProjectionLifecycle::Maintained);
    let r1 = retain_maintained(store, &first, None, "alice").unwrap();
    assert_eq!(
        load_maintained(store, "dossier").unwrap(),
        Some(StoredHead {
            revision: r1.revision.clone(),
            state: first.clone(),
        }),
        "inputs and covered_through load back equal"
    );

    // A no-op that only advances coverage is a new head revision.
    let mut covered = first.clone();
    covered.covered_through = 12;
    assert!(
        retain_maintained(store, &covered, None, "alice").is_err(),
        "an absent expected head is refused once a head exists"
    );
    assert!(retain_maintained(store, &covered, Some("m-stale"), "alice").is_err());
    let r2 = retain_maintained(store, &covered, Some(&r1.revision), "alice").unwrap();
    assert_ne!(r2.revision, r1.revision);
    let loaded = load_maintained(store, "dossier").unwrap().unwrap();
    assert_eq!(loaded.revision, r2.revision);
    assert_eq!(loaded.state, covered);
    assert_eq!(loaded.state.covered_through, 12);

    // The refused commits wrote nothing.
    assert!(retain_maintained(store, &first, Some(&r1.revision), "alice").is_err());
    assert_eq!(
        load_maintained(store, "dossier").unwrap().unwrap().state,
        covered
    );
}

#[test]
fn a_maintained_head_round_trips_through_the_in_memory_store() {
    let backing = Backing::default();
    round_trips(&MemoryStore::open(&backing));
}

#[test]
fn a_maintained_head_round_trips_through_the_file_store() {
    let dir = FileDir::new("round-trip");
    round_trips(&dir.open());
}

#[test]
fn only_a_maintained_projection_is_retained_as_a_head() {
    let backing = Backing::default();
    let store = MemoryStore::open(&backing);
    let pinned = head(ProjectionLifecycle::Pinned);
    assert!(matches!(
        retain_maintained(&store, &pinned, None, "alice"),
        Err(LifecycleError::NotMaintained(ProjectionLifecycle::Pinned))
    ));
    assert_eq!(load_maintained(&store, "dossier").unwrap(), None);
}

// --- restart --------------------------------------------------------------------

/// Two refreshes over the same retrievals: one in a single process, one with
/// the head retained, every handle dropped, the store reopened and the head
/// loaded between them. The second refresh sees the same changes and ends at
/// the same head, `covered_through` included.
fn restart_matches_an_uninterrupted_run<S: ContextStore>(open: &dyn Fn() -> S) {
    let first = examined(
        &[("src-1", "alpha"), ("src-2", "beta v2"), ("src-3", "gamma")],
        4,
    );
    let second = examined(&[("src-1", "alpha v2"), ("src-3", "gamma")], 6);
    let start = head(ProjectionLifecycle::Maintained);

    // Uninterrupted.
    let (mid, changes_one) = advance(&start, &first);
    let (end, changes_two) = advance(&mid, &second);
    assert_eq!(
        changes_two,
        names(&["edited:src-1", "removed:src-2"]),
        "the second refresh tells an edit from a removal"
    );
    assert_eq!(end.covered_through, 9);

    // With a restart after each refresh.
    {
        let store = open();
        let r = retain_maintained(&store, &start, None, "worker").unwrap();
        let (mid_r, changes_one_r) = advance(&start, &first);
        assert_eq!(changes_one_r, changes_one);
        retain_maintained(&store, &mid_r, Some(&r.revision), "worker").unwrap();
        // `store` is dropped here: the worker exits.
    };
    let store = open();
    let loaded = load_maintained(&store, "dossier").unwrap().unwrap();
    assert_eq!(loaded.state, mid, "the head reloads with its evidence");
    let (end_r, changes_two_r) = advance(&loaded.state, &second);
    assert_eq!(changes_two_r, changes_two);
    assert_eq!(
        end_r, end,
        "the head after a restart is the uninterrupted head"
    );
    retain_maintained(&store, &end_r, Some(&loaded.revision), "worker").unwrap();
    drop(store);
    assert_eq!(
        load_maintained(&open(), "dossier").unwrap().unwrap().state,
        end
    );
}

#[test]
fn a_refresh_after_a_restart_over_the_in_memory_store_matches_one_without() {
    let backing = Backing::default();
    restart_matches_an_uninterrupted_run(&|| MemoryStore::open(&backing));
}

#[test]
fn a_refresh_after_a_restart_over_the_file_store_matches_one_without() {
    let dir = FileDir::new("restart");
    restart_matches_an_uninterrupted_run(&|| dir.open());
}

// --- a record retain_pinned wrote -------------------------------------------------

fn old_record_is_refused<S: ContextStore>(store: &S) {
    let pinned = head(ProjectionLifecycle::Pinned).projection;
    retain_pinned(store, &pinned, None, "alice").unwrap();
    match load_maintained(store, "dossier") {
        Err(LifecycleError::NoInputEvidence { id }) => assert_eq!(id, "dossier"),
        other => panic!("a pinned record must be refused by name, got {other:?}"),
    }
    let message = load_maintained(store, "dossier").unwrap_err().to_string();
    assert!(message.contains("without input evidence"), "{message}");
    // The pinned reader still reads it.
    assert_eq!(load_pinned(store, "dossier").unwrap(), Some(pinned));
}

#[test]
fn a_record_written_by_retain_pinned_is_refused_as_having_no_input_evidence() {
    let backing = Backing::default();
    old_record_is_refused(&MemoryStore::open(&backing));
    let dir = FileDir::new("old-record");
    old_record_is_refused(&dir.open());
}
