//! The [`ContextStore`] conformance contract (`architecture.md` §12.1), as a
//! library item so a backend outside this crate can run it
//! (`contextctl-store-contract-export`). It compiles only under the
//! `store-contract` cargo feature: a product enables it in its
//! dev-dependencies and calls [`conformance`] on its own store in a test.
//!
//! `tests/store_port.rs` runs it against the file store and an in-memory
//! store, and shows a store that ignores expected heads fails it.

use super::{
    CommitAck, CommitRequest, ContextStore, IdempotencyKey, ObjectPath, StoreError, StoreResult,
    StoreSnapshot,
};
use serde_json::json;
use std::collections::BTreeMap;

/// Commit the revision `rev` of `kind/id` with the body `id/rev`. `expected`
/// is `None` for no expectation, `Some(None)` for "the head is absent", and
/// `Some(Some(r))` for "the head is `r`".
fn put(
    store: &dyn ContextStore,
    kind: &str,
    id: &str,
    rev: &str,
    expected: Option<Option<&str>>,
    key: Option<IdempotencyKey>,
) -> StoreResult<CommitAck> {
    let path = ObjectPath::revision(kind, id, rev)?;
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
            request_digest: crate::sha256_hex(body.as_bytes()),
            expected_heads,
            result: json!({"id": id, "rev": rev}),
            ..CommitRequest::default()
        },
    )
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    ok.then_some(()).ok_or_else(|| what.to_string())
}

fn head(store: &dyn ContextStore, key: &str) -> Result<Option<String>, String> {
    store.head(key).map_err(|e| e.to_string())
}

fn snapshot(store: &dyn ContextStore) -> Result<StoreSnapshot, String> {
    store.snapshot().map_err(|e| e.to_string())
}

fn revision(kind: &str, id: &str, rev: &str) -> Result<ObjectPath, String> {
    ObjectPath::revision(kind, id, rev).map_err(|e| e.to_string())
}

/// The contract every backend passes. Run it on an empty store: it writes
/// `sources/a` and `sources/b`. `epoch` is an idempotency epoch the backend
/// accepts. The first failed expectation is the error.
pub fn conformance(store: &dyn ContextStore, epoch: u64) -> Result<(), String> {
    let first = put(store, "sources", "a", "r1", Some(None), None).map_err(|e| e.to_string())?;
    check(!first.replayed, "a first commit is not a replay")?;
    check(
        head(store, "sources/a")?.as_deref() == Some("r1"),
        "the head moves to the committed revision",
    )?;
    let obj = revision("sources", "a", "r1")?;
    check(
        store.read_object(&obj).map_err(|e| e.to_string())? == Some(b"a/r1".to_vec()),
        "the committed bytes read back",
    )?;
    check(
        store
            .read_object(&revision("sources", "a", "r9")?)
            .map_err(|e| e.to_string())?
            .is_none(),
        "an uncommitted revision reads as absent",
    )?;

    // A snapshot taken before a commit does not see it.
    let before = snapshot(store)?;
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
    let after = snapshot(store)?;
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
        head(store, "sources/a")?.as_deref() == Some("r2"),
        "a refused commit leaves the head",
    )?;
    check(
        snapshot(store)?.current_at == after.current_at,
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
    let position = snapshot(store)?.current_at;
    let again = put(store, "sources", "b", "r1", Some(None), key()).map_err(|e| e.to_string())?;
    check(again.replayed, "a replayed key says so")?;
    check(
        again.commit_seq == one.commit_seq && again.result == one.result,
        "a replayed key returns the first result",
    )?;
    check(
        snapshot(store)?.current_at == position,
        "a replay writes nothing",
    )?;
    check(
        put(store, "sources", "b", "r2", Some(Some("r1")), key()).is_err(),
        "a reused key with a different request is a conflict",
    )?;
    Ok(())
}
