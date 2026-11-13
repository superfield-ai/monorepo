//! The [`ContextStore`] conformance contract (`architecture.md` §12.1), as a
//! library item so a backend outside this crate can run it
//! (`contextctl-store-contract-export`). It compiles only under the
//! `store-contract` cargo feature: a product enables it in its
//! dev-dependencies and calls [`conformance`] on its own store in a test.
//!
//! `tests/store_port.rs` runs it against the file store and an in-memory
//! store, and shows a store that ignores expected heads fails it.
//!
//! The contract includes withdrawal (`contextctl-maintained-enable-on-store-port`):
//! a purge planned and committed through the port withdraws the source and
//! every projection that depends on it, directly or through another
//! projection, before the next read returns them. A store that passes it can
//! set `maintained::Prerequisites::immediate_withdrawal` truthfully.
//!
//! The contract includes the change feed (`contextctl-change-feed-on-store-port`):
//! the store's salted references are keyed by its snapshot salt and never
//! unsalted, its position is its snapshot's, and its history lists every
//! commit in order with no gap, with the objects and heads each one moved. A
//! store that passes it serves `changes::snapshot_cursor` and
//! `changes::watch_changes`.

use super::{
    purge_marker, CommitAck, CommitRequest, ContextStore, IdempotencyKey, ObjectPath, StoreError,
    StoreResult, StoreSnapshot,
};
use crate::freshness::{DependencyCertificate, ExactRevision, HeadDependency};
use crate::purge::{self, PurgeSubject};
use crate::schema::ProjectionLifecycle;
use crate::template::{load_pinned, retain_pinned, Projection, ProjectionState};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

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
/// `sources/a`, `sources/b` and `sources/c`, and the projections `direct`,
/// `derived` and `unrelated`, then purges `sources/c`, then writes `sources/d`
/// to follow the change feed. `epoch` is an
/// idempotency epoch the backend accepts. The first failed expectation is the
/// error.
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
    withdrawal(store, epoch)?;
    change_feed(store)
}

/// The change feed's needs: a secret, stable salt, the position, and the
/// ordered history after a position.
fn change_feed(store: &dyn ContextStore) -> Result<(), String> {
    let salted =
        |domain: &str, value: &str| store.salted_ref(domain, value).map_err(|e| e.to_string());
    let one = salted("c", "principal|scope|1")?;
    check(
        salted("c", "principal|scope|1")? == one,
        "a salted reference is stable",
    )?;
    check(
        one == snapshot(store)?.salted_ref("c", "principal|scope|1"),
        "a salted reference uses the salt of the store's snapshots",
    )?;
    check(
        one != purge_marker(&[], "c", "principal|scope|1"),
        "a salted reference is salted, never a bare hash of its value",
    )?;
    check(
        one.starts_with("c:") && one.len() >= 18,
        "a salted reference is its domain and a digest",
    )?;
    check(
        salted("c", "other|scope|1")? != one && salted("k", "principal|scope|1")? != one,
        "a salted reference differs for another value or domain",
    )?;

    let position = store.head_commit_seq().map_err(|e| e.to_string())?;
    check(
        position == snapshot(store)?.current_at,
        "the head position is the snapshot's position",
    )?;
    let history = store.changes_since(0).map_err(|e| e.to_string())?;
    let seqs: Vec<u64> = history.iter().map(|c| c.commit_seq).collect();
    check(
        seqs == (1..=position).collect::<Vec<u64>>(),
        "the history lists every commit after a position, in order, with no gap",
    )?;
    check(
        history
            .iter()
            .any(|c| c.purge_markers > 0 && c.objects.is_empty()),
        "the history names a purge barrier as a commit with markers and no object",
    )?;

    let ack = put(store, "sources", "d", "r1", Some(None), None).map_err(|e| e.to_string())?;
    check(
        store.head_commit_seq().map_err(|e| e.to_string())? == ack.commit_seq
            && ack.commit_seq > position,
        "a commit advances the head position to its own",
    )?;
    let after = store.changes_since(position).map_err(|e| e.to_string())?;
    check(
        after.len() == 1 && after[0].commit_seq == ack.commit_seq,
        "the history after a position holds exactly the later commit",
    )?;
    check(
        after[0].objects == ["sources/d/revisions/r1.jsonl"]
            && after[0].heads == [("sources/d".to_string(), "r1".to_string())]
            && after[0].principal == "conformance",
        "a commit's summary names its principal, its object and the head it moved",
    )?;
    check(
        store
            .changes_since(ack.commit_seq)
            .map_err(|e| e.to_string())?
            .is_empty(),
        "the history after the head is empty",
    )?;
    Ok(())
}

/// A pinned projection `id` whose certificate is `cert`.
fn projection(id: &str, cert: DependencyCertificate) -> ProjectionState {
    ProjectionState {
        projection: Projection {
            id: id.into(),
            revision: "p1".into(),
            template_id: "conformance".into(),
            template_revision: "t1".into(),
            lifecycle: ProjectionLifecycle::Pinned,
            sections: BTreeMap::from([("body".to_string(), format!("{id} body"))]),
        },
        incorporated: BTreeSet::new(),
        certificate: Some(cert),
    }
}

fn retain(store: &dyn ContextStore, state: &ProjectionState) -> Result<(), String> {
    retain_pinned(store, state, None, "conformance")
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn exact(kind: &str, id: &str, rev: &str, digest: &str) -> ExactRevision {
    ExactRevision {
        kind: kind.into(),
        id: id.into(),
        revision: rev.into(),
        digest: digest.into(),
    }
}

/// After a purge of `sources/c` commits, the source and every projection that
/// depends on it are absent from the next read of every kind, and nothing else is.
fn withdrawal(store: &dyn ContextStore, epoch: u64) -> Result<(), String> {
    put(store, "sources", "c", "r1", Some(None), None).map_err(|e| e.to_string())?;
    let source = "sources/c/revisions/r1.jsonl";
    let at_c = snapshot(store)?;
    let c_digest = at_c
        .retained_digest(source)
        .ok_or("a committed object has a retained digest")?
        .to_string();
    let a_digest = at_c
        .retained_digest("sources/a/revisions/r2.jsonl")
        .ok_or("a committed object has a retained digest")?
        .to_string();

    // `direct` is built from sources/c, `derived` from `direct`, `unrelated`
    // from sources/a only.
    let direct = projection(
        "direct",
        DependencyCertificate {
            subject: "direct".into(),
            exact: vec![exact("sources", "c", "r1", &c_digest)],
            ..DependencyCertificate::default()
        },
    );
    let derived = projection(
        "derived",
        DependencyCertificate {
            subject: "derived".into(),
            live_heads: vec![HeadDependency {
                key: "projections/direct".into(),
                revision: Some("p1".into()),
            }],
            ..DependencyCertificate::default()
        },
    );
    let unrelated = projection(
        "unrelated",
        DependencyCertificate {
            subject: "unrelated".into(),
            exact: vec![exact("sources", "a", "r2", &a_digest)],
            ..DependencyCertificate::default()
        },
    );
    for p in [&direct, &derived, &unrelated] {
        retain(store, p)?;
    }

    let plan = purge::plan(
        store,
        &PurgeSubject {
            source_id: "c".into(),
            artifact_digests: vec![],
        },
    )
    .map_err(|e| e.to_string())?;
    let planned: Vec<&str> = plan.projections.iter().map(|p| p.id.as_str()).collect();
    check(
        planned == ["derived", "direct"],
        "a purge plan names every dependent projection, directly or through another, and no other",
    )?;
    let before = snapshot(store)?;
    let receipt = purge::withdraw(store, &plan, "conformance", "conformance", epoch)
        .map_err(|e| e.to_string())?;
    check(!receipt.replayed, "a first barrier is not a replay")?;

    // The next read of every kind no longer returns what the barrier withdrew.
    let direct_path = revision("projections", "direct", "p1")?;
    let derived_path = revision("projections", "derived", "p1")?;
    let source_path = revision("sources", "c", "r1")?;
    for (key, path) in [
        ("sources/c", &source_path),
        ("projections/direct", &direct_path),
        ("projections/derived", &derived_path),
    ] {
        check(
            head(store, key)?.is_none(),
            "a withdrawn head reads as absent after the barrier",
        )?;
        check(
            store
                .read_object(path)
                .map_err(|e| e.to_string())?
                .is_none(),
            "a withdrawn object reads as absent after the barrier",
        )?;
    }
    for id in ["direct", "derived"] {
        check(
            load_pinned(store, id).map_err(|e| e.to_string())?.is_none(),
            "a dependent projection is withdrawn before the next load returns it",
        )?;
    }
    let after = snapshot(store)?;
    check(
        after.current_at > before.current_at,
        "a barrier advances the position",
    )?;
    for (key, path) in [
        ("sources/c", source),
        (
            "projections/direct",
            "projections/direct/revisions/p1.jsonl",
        ),
        (
            "projections/derived",
            "projections/derived/revisions/p1.jsonl",
        ),
    ] {
        check(
            after.head(key).is_none(),
            "a snapshot after the barrier lists no withdrawn head",
        )?;
        check(
            after.retained_digest(path).is_none(),
            "a snapshot after the barrier retains no withdrawn object",
        )?;
        check(
            after.is_purged(path),
            "a snapshot after the barrier records the withdrawal",
        )?;
    }
    check(
        after.is_digest_withdrawn(&c_digest),
        "a snapshot after the barrier withdraws the purged content digest",
    )?;

    // Nothing else is withdrawn.
    check(
        load_pinned(store, "unrelated").map_err(|e| e.to_string())? == Some(unrelated),
        "a projection that does not depend on the purged source stays readable",
    )?;
    check(
        head(store, "sources/a")?.as_deref() == Some("r2"),
        "a source that was not purged keeps its head",
    )?;
    check(
        !after.is_purged("sources/a/revisions/r2.jsonl"),
        "a source that was not purged is not marked",
    )?;

    // A retried barrier replays its first commit.
    let again = purge::withdraw(store, &plan, "conformance", "conformance", epoch)
        .map_err(|e| e.to_string())?;
    check(
        again.replayed && again.commit_seq == receipt.commit_seq,
        "a retried barrier replays its first commit",
    )?;
    check(
        snapshot(store)?.current_at == after.current_at,
        "a retried barrier writes nothing",
    )?;
    Ok(())
}
