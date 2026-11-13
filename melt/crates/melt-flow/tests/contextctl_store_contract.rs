//! A product runs contextctl's exported `ContextStore` contract against its own store
//! (feature `contextctl-store-contract-export`). melt-flow enables `store-contract` on its
//! contextctl dev-dependency and calls `contextctl::store::contract::conformance` on a store kept
//! the way a product's database keeps rows: one table of objects keyed by path, one of heads, one
//! of idempotency results, plus one of purge markers. A store that drops the idempotency table
//! fails the same contract, so a pass here is a real check. The contract includes withdrawal
//! (`contextctl-maintained-enable-on-store-port`): a purge committed through the store withdraws
//! the source and every dependent projection before the next read, so a product whose store passes
//! it can set `immediate_withdrawal` and obtain `maintained::Enabled` truthfully. The contract
//! includes the change feed (`contextctl-change-feed-on-store-port`): the store keeps one table
//! of commit summaries and keys cursors with its purge salt, so a product follows its knowledge
//! base from contextctl's own feed instead of a private watermark.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use contextctl::maintained::Prerequisites;
use contextctl::store::contract::conformance;
use contextctl::store::{
    purge_marker, CommitAck, CommitRequest, CommitSummary, ContextStore, IdempotencyKey,
    ObjectPath, StoreError, StoreResult, StoreSnapshot,
};

#[derive(Default)]
struct Tables {
    seq: u64,
    heads: BTreeMap<String, String>,
    /// path to (digest, bytes)
    objects: BTreeMap<String, (String, Vec<u8>)>,
    /// idempotency key to (request digest, first ack)
    results: BTreeMap<IdempotencyKey, (String, CommitAck)>,
    /// purge markers a withdrawal committed, salted with [`SALT`]
    markers: BTreeSet<String>,
    /// one row per commit, oldest first: the change feed's history
    history: Vec<CommitSummary>,
}

/// The product's secret purge-marker salt.
const SALT: &[u8] = b"product-salt";

impl Tables {
    fn withdrawn(&self, relative: &str) -> bool {
        self.markers.contains(&purge_marker(SALT, "p", relative))
    }

    fn replay(&self, request: &CommitRequest) -> Option<StoreResult<CommitAck>> {
        let key = request.idempotency.as_ref()?;
        let (digest, ack) = self.results.get(key)?;
        Some(if *digest != request.request_digest {
            Err(StoreError::IdempotencyConflict { key: key.clone() })
        } else {
            Ok(CommitAck {
                replayed: true,
                ..ack.clone()
            })
        })
    }

    fn remember(&mut self, on: bool, request: CommitRequest, ack: &CommitAck) {
        if let (true, Some(key)) = (on, request.idempotency) {
            self.results
                .insert(key, (request.request_digest, ack.clone()));
        }
    }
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
        )
        .with_purge_markers(SALT.to_vec(), t.markers.clone()))
    }

    fn head(&self, key: &str) -> StoreResult<Option<String>> {
        let t = self.tables.lock().unwrap();
        let Some(rev) = t.heads.get(key) else {
            return Ok(None);
        };
        let withdrawn = key
            .split_once('/')
            .is_some_and(|(kind, id)| t.withdrawn(&format!("{kind}/{id}/revisions/{rev}.jsonl")));
        Ok((!withdrawn).then(|| rev.clone()))
    }

    fn read_object(&self, path: &ObjectPath) -> StoreResult<Option<Vec<u8>>> {
        let t = self.tables.lock().unwrap();
        if t.withdrawn(&path.relative()) {
            return Ok(None);
        }
        Ok(t.objects.get(&path.relative()).map(|(_, b)| b.clone()))
    }

    fn commit_withdrawal(&self, request: CommitRequest) -> StoreResult<CommitAck> {
        let mut t = self.tables.lock().unwrap();
        if let Some(replay) = t.replay(&request) {
            return replay;
        }
        t.seq += 1;
        t.markers.extend(request.purge_markers.iter().cloned());
        let row = CommitSummary {
            commit_seq: t.seq,
            principal: request.principal.clone(),
            objects: vec![],
            heads: vec![],
            purge_markers: request.purge_markers.len(),
        };
        t.history.push(row);
        let ack = CommitAck {
            commit_seq: t.seq,
            result: request.result.clone(),
            replayed: false,
        };
        t.remember(self.remember, request, &ack);
        Ok(ack)
    }

    fn commit_object(
        &self,
        path: ObjectPath,
        bytes: &[u8],
        request: CommitRequest,
    ) -> StoreResult<CommitAck> {
        let mut t = self.tables.lock().unwrap();
        if let Some(replay) = t.replay(&request) {
            return replay;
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
        let row = CommitSummary {
            commit_seq: t.seq,
            principal: request.principal.clone(),
            objects: vec![path.relative()],
            heads: vec![(path.head_key(), path.revision_id().to_string())],
            purge_markers: 0,
        };
        t.history.push(row);
        t.heads
            .insert(path.head_key(), path.revision_id().to_string());
        t.objects.insert(path.relative(), (digest, bytes.to_vec()));
        let ack = CommitAck {
            commit_seq: t.seq,
            result: request.result.clone(),
            replayed: false,
        };
        t.remember(self.remember, request, &ack);
        Ok(ack)
    }

    fn salted_ref(&self, domain: &str, value: &str) -> StoreResult<String> {
        Ok(purge_marker(SALT, domain, value))
    }

    fn changes_since(&self, after: u64) -> StoreResult<Vec<CommitSummary>> {
        let t = self.tables.lock().unwrap();
        Ok(t.history
            .iter()
            .filter(|c| c.commit_seq > after)
            .cloned()
            .collect())
    }
}

#[test]
fn a_product_store_passes_the_exported_contextctl_contract() {
    conformance(&ProductStore::new(true), 1).unwrap();
}

#[test]
fn a_product_store_that_passes_the_contract_enables_maintained_heads() {
    let withdraws = conformance(&ProductStore::new(true), 1).is_ok();
    assert!(Prerequisites {
        dependency_checking: withdraws,
        immediate_withdrawal: withdraws,
        real_consumer: true,
    }
    .enable()
    .is_ok());
}

#[test]
fn a_product_store_without_idempotency_fails_the_exported_contract() {
    // Without the table the replay is a second commit, which the head it already moved refuses.
    let err = conformance(&ProductStore::new(false), 1).unwrap_err();
    assert!(err.contains("sources/b"), "{err}");
}
