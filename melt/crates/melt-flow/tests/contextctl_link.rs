//! A Melt crate links `contextctl` with `default-features = false` (feature
//! `contextctl-library-for-products`) and assembles a bundle from content an app-supplied store
//! holds. The store is an in-memory `ContextStore`, the port of `contextctl-store-port`. The
//! library-only build reads no git revision and no working tree, so the content reaches the
//! assembler through `ContentSource`, over the store. The test links no ctl crate and spawns
//! nothing.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use contextctl::store::{
    CommitAck, CommitRequest, CommitSummary, ContextStore, ObjectPath, StoreError, StoreResult,
    StoreSnapshot,
};
use contextctl::{
    assemble_from, sha256_hex, AssembleRequest, Assembled, Budget, ContentSource, InstructionRoot,
    Provenance, ReadOutcome, Source, TaskSpec, TokenizerProfile,
};

/// A store that keeps its objects in a map, as a product's own database would.
#[derive(Default)]
struct MemoryStore {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    seq: u64,
    heads: BTreeMap<String, String>,
    /// relative path to (digest, bytes)
    objects: BTreeMap<String, (String, Vec<u8>)>,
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
        for (key, expected) in &request.expected_heads {
            let current = s.heads.get(key).cloned();
            if *expected != current {
                return Err(StoreError::ExpectedHeadMismatch {
                    key: key.clone(),
                    expected: expected.clone(),
                    actual: current,
                });
            }
        }
        s.seq += 1;
        s.heads
            .insert(path.head_key(), path.revision_id().to_string());
        s.objects
            .insert(path.relative(), (sha256_hex(bytes), bytes.to_vec()));
        Ok(CommitAck {
            commit_seq: s.seq,
            result: request.result,
            replayed: false,
        })
    }

    /// This store serves assembly only. It never purges, so it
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

/// The store's `sources` objects as a content source: a file at a relative path is the object
/// `sources/<sha256 of the path>/revisions/r1`.
struct StoreSource<'a> {
    store: &'a dyn ContextStore,
}

fn object_of(path: &str) -> ObjectPath {
    ObjectPath::revision("sources", &sha256_hex(path.as_bytes()), "r1").unwrap()
}

fn put(store: &MemoryStore, path: &str, content: &str) {
    store
        .commit_object(
            object_of(path),
            content.as_bytes(),
            CommitRequest {
                principal: "test".into(),
                request_digest: sha256_hex(content.as_bytes()),
                ..CommitRequest::default()
            },
        )
        .unwrap();
}

impl ContentSource for StoreSource<'_> {
    fn provenance(&self) -> Provenance {
        Provenance::Caller {
            revision: format!(
                "memory@{}",
                self.store
                    .snapshot()
                    .expect("the memory store reads")
                    .current_at
            ),
        }
    }

    /// The digest of every retained object's path and content digest, in path order.
    fn source_digest(&self) -> String {
        let snap = self.store.snapshot().expect("the memory store reads");
        let mut text = String::new();
        for path in snap.retained_paths() {
            text.push_str(path);
            text.push(' ');
            text.push_str(snap.retained_digest(path).unwrap_or(""));
            text.push('\n');
        }
        sha256_hex(text.as_bytes())
    }

    fn mutable(&self) -> bool {
        false
    }

    fn read(&self, normalized: &str) -> Result<ReadOutcome, String> {
        match self.store.read_object(&object_of(normalized)) {
            Ok(Some(bytes)) => Ok(ReadOutcome::Content(bytes)),
            Ok(None) => Ok(ReadOutcome::Missing),
            Err(e) => Err(e.to_string()),
        }
    }
}

fn request() -> AssembleRequest {
    AssembleRequest {
        // Not read: the content comes through `assemble_from`.
        source: Source::WorkingTree {
            root: PathBuf::from("unused"),
        },
        task: TaskSpec {
            id: "task-1".into(),
            revision: "r1".into(),
            text: "Summarize the brief.".into(),
            touchpoints: vec!["docs/brief.md".into()],
            tests: vec![],
        },
        instruction_roots: vec![InstructionRoot {
            path: "AGENTS.md".into(),
            required: true,
        }],
        source_roots: vec!["docs".into()],
        deny_globs: vec![],
        budget: Budget {
            max_tokens: 10_000,
            tokenizer: TokenizerProfile {
                name: "bytes-4".into(),
                bytes_per_token: 4,
            },
        },
    }
}

fn store_with(brief: &str) -> MemoryStore {
    let store = MemoryStore::default();
    put(&store, "AGENTS.md", "Follow the house rules.");
    put(&store, "docs/brief.md", brief);
    store
}

fn run(store: &MemoryStore) -> Assembled {
    assemble_from(&request(), &StoreSource { store }).expect("assembles")
}

#[test]
fn a_bundle_assembled_through_an_app_store_is_byte_identical_across_runs() {
    let store = store_with("Revenue grew.");
    let (a, b) = (run(&store), run(&store));
    assert_eq!(
        serde_json::to_vec(&a.manifest.items).unwrap(),
        serde_json::to_vec(&b.manifest.items).unwrap()
    );
    assert_eq!(
        serde_json::to_vec(&a.manifest).unwrap(),
        serde_json::to_vec(&b.manifest).unwrap()
    );
    assert_eq!(
        serde_json::to_vec(&a.bundle).unwrap(),
        serde_json::to_vec(&b.bundle).unwrap()
    );
    assert_eq!(a.manifest.source_digest, b.manifest.source_digest);
    assert_eq!(a.manifest.cache_key, b.manifest.cache_key);
    // The instruction root, the task spec and the touchpoint all arrived from the store.
    assert_eq!(a.manifest.items.len(), 3, "{:?}", a.manifest.items);
    assert!(a.manifest.omitted.is_empty(), "{:?}", a.manifest.omitted);
    let text = serde_json::to_string(&a.bundle).unwrap();
    assert!(text.contains("Revenue grew."), "{text}");
    assert!(text.contains("Follow the house rules."), "{text}");
}

#[test]
fn defeat_one_item_with_changed_content_gives_a_different_digest() {
    let before = run(&store_with("Revenue grew."));
    let after = run(&store_with("Revenue fell."));
    assert_ne!(before.manifest.source_digest, after.manifest.source_digest);
    assert_ne!(before.manifest.cache_key, after.manifest.cache_key);
    assert_ne!(
        serde_json::to_vec(&before.bundle).unwrap(),
        serde_json::to_vec(&after.bundle).unwrap()
    );
}

#[test]
fn assemble_never_invents_content_for_a_source_it_cannot_read() {
    // `assemble` reads `request.source`. With the harness feature off there is no reader and it
    // refuses. With it on (another crate of a workspace build turned it on) the working tree
    // `unused` does not exist and it refuses too. Either way no bundle comes out of nothing.
    assert!(contextctl::assemble(&request()).is_err());
}
