//! A product runs contextctl's exported `ContextStore` contract against its own store
//! (feature `contextctl-store-contract-export`). melt-flow enables `store-contract` on its
//! contextctl dev-dependency and calls `contextctl::store::contract::conformance` on a store kept
//! the way a product's database keeps rows: one table of objects keyed by path, one of heads, one
//! of idempotency results. A store that drops the idempotency table fails the same contract, so a
//! pass here is a real check.

use std::collections::BTreeMap;
use std::sync::Mutex;

use contextctl::store::contract::conformance;
use contextctl::store::{
    CommitAck, CommitRequest, ContextStore, IdempotencyKey, ObjectPath, StoreError, StoreResult,
    StoreSnapshot,
};

#[derive(Default)]
struct Tables {
    seq: u64,
    heads: BTreeMap<String, String>,
    /// path to (digest, bytes)
    objects: BTreeMap<String, (String, Vec<u8>)>,
    /// idempotency key to (request digest, first ack)
    results: BTreeMap<IdempotencyKey, (String, CommitAck)>,
}

/// The product's store. `remember` off drops the idempotency table: the broken variant.
struct ProductStore {
    tables: Mutex<Tables>,
    remember: bool,
}

impl ProductStore {
    fn new(remember: bool) -> Self {
        ProductStore {
            tables: Mutex::new(Tables::default()),
            remember,
        }
    }
}

impl ContextStore for ProductStore {
    fn snapshot(&self) -> StoreResult<StoreSnapshot> {
        let t = self.tables.lock().unwrap();
        Ok(StoreSnapshot::new(
            "product",
            t.seq,
            t.heads.clone(),
            t.objects
                .iter()
                .map(|(p, (d, _))| (p.clone(), d.clone()))
                .collect(),
        ))
    }

    fn head(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(self.tables.lock().unwrap().heads.get(key).cloned())
    }

    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        let t = self.tables.lock().unwrap();
        Ok(t.objects.get(&path.relative()).map(|(_, b)| b.clone()))
    }

    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        let mut t = self.tables.lock().unwrap();
        if let Some(key) = &request.idempotency {
            if let Some((digest, ack)) = t.results.get(key) {
                if *digest != request.request_digest {
                    return Err(StoreError::IdempotencyConflict { key: key.clone() });
                }
                return Ok(CommitAck {
                    replayed: true,
                    ..ack.clone()
                });
            }
        }
        for (key, expected) in &request.expected_heads {
            let current = t.heads.get(key).cloned();
            if *expected != current {
                return Err(StoreError::ExpectedHeadMismatch {
                    key: key.clone(),
                    expected: expected.clone(),
                    actual: current,
                });
            }
        }
        let digest = contextctl::sha256_hex(bytes);
        if let Some((existing, _)) = t.objects.get(&path.relative()) {
            if *existing != digest {
                return Err(StoreError::ObjectExists {
                    path: path.relative(),
                });
            }
        }
        t.seq += 1;
        t.heads
            .insert(path.head_key(), path.revision_id().to_string());
        t.objects.insert(path.relative(), (digest, bytes.to_vec()));
        let ack = CommitAck {
            commit_seq: t.seq,
            result: request.result.clone(),
            replayed: false,
        };
        if let (true, Some(key)) = (self.remember, request.idempotency) {
            t.results.insert(key, (request.request_digest, ack.clone()));
        }
        Ok(ack)
    }
}

#[test]
fn a_product_store_passes_the_exported_contextctl_contract() {
    conformance(&ProductStore::new(true), 1).unwrap();
}

#[test]
fn a_product_store_without_idempotency_fails_the_exported_contract() {
    // Without the table the replay is a second commit, which the head it already moved refuses.
    let err = conformance(&ProductStore::new(false), 1).unwrap_err();
    assert!(err.contains("sources/b"), "{err}");
}
